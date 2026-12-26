//! The widget behind the `view()` functions of the basic and advanced webviews.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use iced::advanced::widget::{operation, tree, Meta, Operation, Tree};
use iced::advanced::{image, layout, renderer, Layout, Shell, Widget};
use iced::mouse::{self, Interaction};
use iced::{keyboard, touch, window, Color, Element, Event, Length, Point, Rectangle, Size};

use crate::engines::Engine;
use crate::webview::common::Focus;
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
    Focus(ViewId, bool),
}

/// Kept in the widget tree, so it outlives the widget, which is built anew for every message.
#[derive(Default)]
pub(crate) struct InputState {
    focused: bool,
    window_unfocused: bool,
    /// The view the webview was told to focus, with its claim.
    told: Option<(ViewId, Arc<()>)>,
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
    /// The same for the scale: two windows can show views of one webview.
    scale_sent: Option<(ViewId, f32, f32)>,
    /// The view drawn last.
    shown: Option<ViewId>,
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
            Event::Window(window::Event::Focused) => {
                self.window_unfocused = false;
                None
            }
            Event::Window(window::Event::Unfocused) => {
                self.window_unfocused = true;
                None
            }
            _ => None,
        }
    }

    /// Compare the focus with what the webview was told.
    fn update_focus(&mut self, id: ViewId, focus: &Focus) -> Option<ViewEvent> {
        let wanted = (self.focused && !self.window_unfocused).then_some(id);
        let told = self.told.as_ref().map(|(id, _)| *id);
        if wanted == told {
            return None;
        }
        self.told = wanted.map(|id| (id, focus.claim()));
        let lost = told.map(|id| ViewEvent::Focus(id, false));
        wanted.map(|id| ViewEvent::Focus(id, true)).or(lost)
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
                self.enter();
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
                self.enter();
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

    fn enter(&mut self) {
        if !std::mem::replace(&mut self.inside, true) {
            // A view that competed for the size or the scale may be gone.
            self.resize_sent = None;
            self.scale_sent = None;
        }
    }

    /// Compare the scale of the view with the one of the window.
    fn update_scale(&mut self, id: ViewId, scale: f32, window_scale: f32) -> Option<ViewEvent> {
        let rescale = Some((id, window_scale, scale));
        if window_scale == scale || self.scale_sent == rescale {
            return None;
        }
        self.scale_sent = rescale;
        Some(ViewEvent::Scale(window_scale))
    }
}

impl operation::Focusable for InputState {
    fn is_focused(&self) -> bool {
        self.focused
    }

    fn focus(&mut self) {
        self.focused = true;
    }

    fn unfocus(&mut self) {
        self.focused = false;
    }
}

/// Tab and Shift+Tab, which move the focus inside a page.
fn is_tab(event: &Event) -> bool {
    matches!(
        event,
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Tab),
            modifiers,
            ..
        }) if !(modifiers.control() || modifiers.alt() || modifiers.logo())
    )
}

/// The part that doesn't depend on the kind of frame.
struct Input<'a, F> {
    id: ViewId,
    view_size: Size<u32>,
    scale: f32,
    scale_observer: Arc<AtomicU32>,
    focus: &'a Focus,
    takes_tab: bool,
    has_cursor: bool,
    cursor: Interaction,
    to_action: F,
}

impl<F> Input<'_, F> {
    /// Publish everything the webview has to know. `window_scale` includes the app's own factor.
    fn update<A>(
        &self,
        state: &mut InputState,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        window_scale: Option<f32>,
        shell: &mut Shell<'_, A>,
    ) where
        F: Fn(ViewEvent) -> A,
    {
        let input = state.update(event, bounds, cursor, self.id, self.view_size);
        let focus = state.update_focus(self.id, self.focus);
        let rescale = match event {
            Event::Window(window::Event::RedrawRequested(_)) => {
                if let (None, Some(id)) = (&focus, self.focus.abandoned()) {
                    shell.publish((self.to_action)(ViewEvent::Focus(id, false)));
                }
                // The widget that knew about the cursor may be gone.
                let is_new = state.shown.replace(self.id) != Some(self.id);
                if is_new && self.has_cursor && state.pressed.is_empty() {
                    let left = ViewEvent::Mouse(mouse::Event::CursorLeft, state.last);
                    shell.publish((self.to_action)(left));
                }
                window_scale.and_then(|window_scale| {
                    self.scale_observer
                        .store(window_scale.to_bits(), Ordering::Relaxed);
                    state.update_scale(self.id, self.scale, window_scale)
                })
            }
            // The renderer learns the scale in the next frame, which iced only draws for a new size.
            Event::Window(window::Event::Rescaled(_)) => {
                shell.request_redraw();
                None
            }
            _ => None,
        };
        for event in [focus, input, rescale].into_iter().flatten() {
            shell.publish((self.to_action)(event));
        }
        if self.takes_tab && state.focused && is_tab(event) {
            shell.capture_event();
        }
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
    focus: &'a Focus,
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
        focus,
        takes_tab: engine.takes_tab(),
        has_cursor: engine.has_cursor(id),
        cursor: engine.get_cursor(id),
        to_action,
    };

    // Engines that scroll on their own report no height and draw a frame of the view's size.
    // Writing it to a texture spares iced's image cache a new entry per frame.
    #[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
    if engine.get_content_height(id) <= 0.0 {
        let frame = ShaderFrame {
            id,
            image: engine.get_view(id),
            scale,
            #[cfg(feature = "blitz")]
            gpu_frame: engine.gpu_frame(id),
        };
        return iced::Widget::boxed(ViewWidget { input, frame });
    }

    let frame = ImageFrame {
        image: engine.get_view(id),
        patch: engine.get_patch(id),
        scale,
        selection_rects: engine.get_selection_rects(id),
        scroll_y: engine.get_scroll_y(id),
    };
    iced::Widget::boxed(ViewWidget { input, frame })
}

/// How the content of a view is drawn.
trait Frame<Renderer> {
    fn draw(&self, renderer: &mut Renderer, layout: Layout, viewport: &Rectangle);
}

/// One type for every kind of frame, so the state survives when a view changes its kind.
struct ViewWidget<'a, F, D> {
    input: Input<'a, F>,
    frame: D,
}

impl<F, D> Meta for ViewWidget<'_, F, D> {}

impl<A, F, D, Theme, Renderer> Widget<A, Theme, Renderer> for ViewWidget<'_, F, D>
where
    F: Fn(ViewEvent) -> A,
    D: Frame<Renderer>,
    Renderer: iced::advanced::Renderer,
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

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) {
        tree.size = limits.max;
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.frame.draw(renderer, layout, viewport);
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout,
        _viewport: &Rectangle,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let state = tree.state.downcast_mut::<InputState>();
        operation.focusable(None, layout.bounds(), state);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        shell: &mut Shell<'_, A>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<InputState>();
        let window_scale = renderer.scale().map(renderer::Scale::total);
        self.input
            .update(state, event, layout.bounds(), cursor, window_scale, shell);
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> Interaction {
        self.input.mouse_interaction(layout.bounds(), cursor)
    }
}

/// Shows an image of the whole page, moved by the scroll offset.
struct ImageFrame<'a> {
    image: &'a ImageInfo,
    /// Images that cover rows of `image`, by the first row.
    patch: &'a [(u32, ImageInfo)],
    /// The scale the image was drawn at.
    scale: f32,
    selection_rects: &'a [[f32; 4]],
    scroll_y: f32,
}

impl<Renderer> Frame<Renderer> for ImageFrame<'_>
where
    Renderer: iced::advanced::Renderer + image::Renderer<Handle = image::Handle>,
{
    fn draw(&self, renderer: &mut Renderer, layout: Layout, viewport: &Rectangle) {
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
        // Whole pixels, rounded like in iced's wgpu renderer. The software renderer doesn't round,
        // and would show a seam around the patch.
        let pixel = |length: f32| (length * self.scale + 0.001).round();
        let origin = Point::new(pixel(bounds.x), pixel(bounds.y - self.scroll_y));
        // The size an image was drawn at, so its pixels match those of the screen.
        let place = |row: u32, image: &ImageInfo| Rectangle {
            x: origin.x / self.scale,
            y: (origin.y + row as f32) / self.scale,
            width: image.image_width() as f32 / self.scale,
            height: image.image_height() as f32 / self.scale,
        };
        let draw = |renderer: &mut Renderer, row, image: &ImageInfo| {
            let handle = image::Image::new(image.as_handle());
            let handle = handle.filter_method(image::FilterMethod::Nearest);
            renderer.draw_image(handle, place(row, image), *viewport);
        };
        renderer.with_layer(bounds, |renderer| draw(renderer, 0, self.image));

        // Within one layer, iced draws images above quads.
        if !self.patch.is_empty() {
            renderer.with_layer(bounds, |renderer| {
                for (row, image) in self.patch {
                    fill(renderer, place(*row, image), Color::WHITE);
                    draw(renderer, *row, image);
                }
            });
        }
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
}

/// Shows a frame of the view's size through a texture of its own.
#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
struct ShaderFrame<'a> {
    id: ViewId,
    image: &'a ImageInfo,
    /// The scale the frame was drawn at.
    scale: f32,
    #[cfg(feature = "blitz")]
    gpu_frame: Option<crate::engines::GpuFrameHandle>,
}

#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
impl Frame<iced::Renderer> for ShaderFrame<'_> {
    fn draw(&self, renderer: &mut iced::Renderer, layout: Layout, viewport: &Rectangle) {
        // iced doesn't export the renderer's trait for primitives, only this widget.
        let shader = shader::Shader::new(self);
        let tree = Tree::new::<(), (), iced::Renderer>(&shader);
        Widget::<(), (), iced::Renderer>::draw(
            &shader,
            &tree,
            renderer,
            &(),
            &renderer::Style::default(),
            layout,
            mouse::Cursor::Unavailable,
            viewport,
        );
    }
}

#[cfg(any(feature = "servo", feature = "cef", feature = "blitz"))]
impl shader::Program<()> for ShaderFrame<'_> {
    type State = ();
    type Primitive = WebViewPrimitive;

    fn draw(&self, _state: &(), _cursor: mouse::Cursor, bounds: Rectangle) -> WebViewPrimitive {
        WebViewPrimitive {
            id: self.id,
            pixels: self.image.pixels(),
            width: self.image.image_width(),
            height: self.image.image_height(),
            frame_width: bounds.width * self.scale,
            origin: AtomicU32::new(0),
            #[cfg(feature = "blitz")]
            gpu_frame: self.gpu_frame.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
