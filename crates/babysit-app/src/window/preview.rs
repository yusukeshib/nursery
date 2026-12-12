//! The image preview sheet: an image of the transcript as large as fits
//! the window, zoomed with a pinch (a trackpad's on the Mac, two fingers
//! on iOS, see `crate::ios_pinch`) or a double click / double tap, and
//! moved with a scroll (two fingers on a trackpad, one on a touch screen)
//! while zoomed in.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Download, WindowView};
use crate::style::{self, Palette};

/// Space kept around the image at its fitted size.
const MARGIN: f32 = 48.;
/// The most an image is zoomed in, relative to its fitted size.
const MAX_ZOOM: f32 = 8.;
/// The zoom a double click or a double tap goes to.
const DOUBLE_CLICK_ZOOM: f32 = 2.5;

/// An image shown in the preview sheet.
pub struct Preview {
    pub(super) image: Arc<Image>,
    /// Its size in pixels, when its header could be read.
    pub(super) size: Option<(f32, f32)>,
    pub(super) zoom: Zoom,
}

/// How a preview is zoomed and moved: `scale` times its fitted size, its
/// center `offset` from the window's center (in points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    pub scale: f32,
    pub offset: (f32, f32),
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            scale: 1.,
            offset: (0., 0.),
        }
    }
}

impl Zoom {
    pub fn zoomed(&self) -> bool {
        self.scale > 1.
    }

    /// Zooms by `factor` keeping the point at `anchor` (from the window's
    /// center) where it is. `fit` is the image's fitted size and `view`
    /// the window's.
    pub fn zoom_at(&mut self, factor: f32, anchor: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if !factor.is_finite() || factor <= 0. {
            return;
        }
        let scale = (self.scale * factor).clamp(1., MAX_ZOOM);
        let k = scale / self.scale;
        self.offset = (
            anchor.0 - (anchor.0 - self.offset.0) * k,
            anchor.1 - (anchor.1 - self.offset.1) * k,
        );
        self.scale = scale;
        self.clamp(fit, view);
    }

    /// Moves the zoomed image by `delta`; at the fitted size it stays.
    pub fn pan(&mut self, delta: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if !self.zoomed() {
            return;
        }
        self.offset = (self.offset.0 + delta.0, self.offset.1 + delta.1);
        self.clamp(fit, view);
    }

    /// A double click: back to the fitted size when zoomed in, else in to
    /// [`DOUBLE_CLICK_ZOOM`] at `anchor`.
    pub fn toggle_at(&mut self, anchor: (f32, f32), fit: (f32, f32), view: (f32, f32)) {
        if self.zoomed() {
            *self = Self::default();
        } else {
            self.zoom_at(DOUBLE_CLICK_ZOOM, anchor, fit, view);
        }
    }

    /// Keeps the image over the window: on an axis where it is larger than
    /// the window its edges do not come inside the window's, and where it
    /// is not it stays centered.
    fn clamp(&mut self, fit: (f32, f32), view: (f32, f32)) {
        let axis = |offset: f32, fit: f32, view: f32| {
            let max = ((fit * self.scale - view) / 2.).max(0.);
            offset.clamp(-max, max)
        };
        self.offset = (
            axis(self.offset.0, fit.0, view.0),
            axis(self.offset.1, fit.1, view.1),
        );
    }
}

/// The size `size` (pixels, when known) is shown at in a window of `view`:
/// as large as fits inside the margins, its aspect kept; without a size,
/// the whole room (the image is contained in it).
fn fitted(size: Option<(f32, f32)>, view: (f32, f32)) -> (f32, f32) {
    let room = (
        (view.0 - 2. * MARGIN).max(40.),
        (view.1 - 2. * MARGIN).max(40.),
    );
    match size {
        Some((w, h)) if w > 0. && h > 0. => {
            let scale = (room.0 / w).min(room.1 / h);
            (w * scale, h * scale)
        }
        _ => room,
    }
}

fn viewport(window: &Window) -> (f32, f32) {
    let v = window.viewport_size();
    (f32::from(v.width), f32::from(v.height))
}

/// `p` (window coordinates) from the window's center.
fn from_center(p: Point<Pixels>, view: (f32, f32)) -> (f32, f32) {
    (f32::from(p.x) - view.0 / 2., f32::from(p.y) - view.1 / 2.)
}

impl WindowView {
    /// Opens the preview sheet on `image` (`size` in pixels, when known).
    pub fn open_preview(
        &mut self,
        image: Arc<Image>,
        size: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview = Some(Preview {
            image,
            size,
            zoom: Zoom::default(),
        });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Closes the preview sheet; the composer gets focus again.
    pub fn close_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn preview_open(&self) -> bool {
        self.preview.is_some()
    }

    #[cfg(test)]
    pub fn preview_zoom(&self) -> Option<Zoom> {
        self.preview.as_ref().map(|p| p.zoom)
    }

    /// Changes the preview's zoom with `f(zoom, fitted size, window size)`.
    pub(super) fn update_preview_zoom(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Zoom, (f32, f32), (f32, f32)),
    ) {
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let view = viewport(window);
        let before = p.zoom;
        f(&mut p.zoom, fitted(p.size, view), view);
        if p.zoom != before {
            cx.notify();
        }
    }

    /// The preview sheet: the image over a dimmed backdrop. A click on the
    /// backdrop closes it unless the image is zoomed in; the close button
    /// and Esc always do.
    pub(super) fn render_preview(
        &self,
        p: &Preview,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pal = *Palette::global(cx);
        let view = viewport(window);
        let fit = fitted(p.size, view);
        let (w, h) = (fit.0 * p.zoom.scale, fit.1 * p.zoom.scale);
        let left = view.0 / 2. + p.zoom.offset.0 - w / 2.;
        let top = view.1 / 2. + p.zoom.offset.1 - h / 2.;
        let mut image = img(p.image.clone()).size_full();
        if p.size.is_none() {
            image = image.object_fit(ObjectFit::Contain);
        }
        let zoomed = p.zoom.zoomed();
        let close_button = div()
            .id("image-preview-close")
            .absolute()
            .top(px(16.))
            .right(px(16.))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(pal.window)
            .border_1()
            .border_color(pal.separator)
            .shadow_sm()
            .cursor_pointer()
            .child(
                Icon::new(IconName::Close)
                    .with_size(px(14.))
                    .text_color(pal.secondary),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|v, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                v.close_preview(window, cx)
            }))
            .test_support();
        let download = p.image.clone();
        let image = div()
            .id("image-preview-image")
            .absolute()
            .left(px(left))
            .top(px(top))
            .w(px(w))
            .h(px(h))
            .when(!zoomed, |d| d.rounded(px(style::RADIUS)).shadow_lg())
            .overflow_hidden()
            .on_click(cx.listener(|v, e: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if e.click_count() == 2 {
                    let view = viewport(window);
                    let anchor = from_center(e.position(), view);
                    v.update_preview_zoom(window, cx, |z, fit, view| {
                        z.toggle_at(anchor, fit, view)
                    });
                }
            }))
            .child(image);
        // On the Mac: Download in its context menu, or dragged out.
        let image = crate::interpret::downloadable(
            image,
            cx.entity().downgrade(),
            Rc::new(move |_| Some(Download::Image(download.clone()))),
        );
        div()
            .id("image-preview")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .overflow_hidden()
            .bg(hsla(0., 0., 0., if zoomed { 0.85 } else { 0.55 }))
            // Not a window move or a text selection under the sheet.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                if !zoomed {
                    v.close_preview(window, cx)
                }
            }))
            .on_pinch(cx.listener(|v, e: &PinchEvent, window, cx| {
                cx.stop_propagation();
                let anchor = from_center(e.position, viewport(window));
                v.update_preview_zoom(window, cx, |z, fit, view| {
                    z.zoom_at(1. + e.delta, anchor, fit, view)
                });
            }))
            // The transcript under the sheet does not scroll.
            .on_scroll(cx.listener(|v, e: &ScrollEvent, window, cx| {
                cx.stop_propagation();
                let d = e.delta.pixel_delta(window.line_height());
                v.update_preview_zoom(window, cx, |z, fit, view| {
                    z.pan((f32::from(d.x), f32::from(d.y)), fit, view)
                });
            }))
            .child(image)
            .child(close_button)
            .test_support()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use super::{DOUBLE_CLICK_ZOOM, MAX_ZOOM, Zoom, fitted};

    const FIT: (f32, f32) = (400., 300.);
    const VIEW: (f32, f32) = (800., 600.);

    #[test]
    fn fitted_keeps_the_aspect_inside_the_margins() {
        assert_eq!(fitted(Some((1000., 500.)), VIEW), (704., 352.));
        let (w, h) = fitted(Some((100., 1000.)), VIEW);
        assert!((w - 50.4).abs() < 1e-3 && (h - 504.).abs() < 1e-3);
        // Unknown size: the whole room.
        assert_eq!(fitted(None, VIEW), (704., 504.));
    }

    #[test]
    fn zoom_keeps_the_anchor_still_and_stays_in_range() {
        let mut z = Zoom::default();
        // The center stays the center.
        z.zoom_at(2., (0., 0.), FIT, VIEW);
        assert_eq!(
            z,
            Zoom {
                scale: 2.,
                offset: (0., 0.)
            }
        );
        // A point right of the center stays under the pointer: the image
        // moves left by as much as the point moves right in it.
        let mut z = Zoom::default();
        z.zoom_at(3., (100., 0.), FIT, VIEW);
        assert_eq!(z.offset, (-200., 0.));
        // Not below the fitted size, not above the maximum.
        z.zoom_at(0.1, (0., 0.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
        z.zoom_at(100., (0., 0.), FIT, VIEW);
        assert_eq!(z.scale, MAX_ZOOM);
        // Nonsense factors change nothing.
        let before = z;
        z.zoom_at(f32::NAN, (0., 0.), FIT, VIEW);
        z.zoom_at(-1., (0., 0.), FIT, VIEW);
        assert_eq!(z, before);
    }

    #[test]
    fn pan_only_while_zoomed_and_never_past_the_edges() {
        let mut z = Zoom::default();
        z.pan((50., 50.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
        // At 3x the image is 1200x900 in an 800x600 window: 200 and 150
        // of room each way.
        z.zoom_at(3., (0., 0.), FIT, VIEW);
        z.pan((50., -20.), FIT, VIEW);
        assert_eq!(z.offset, (50., -20.));
        z.pan((1000., -1000.), FIT, VIEW);
        assert_eq!(z.offset, (200., -150.));
        // At 1.5x it is 600x450, smaller than the window: centered.
        let mut z = Zoom::default();
        z.zoom_at(1.5, (300., 200.), FIT, VIEW);
        assert_eq!(z.offset, (0., 0.));
    }

    #[test]
    fn double_click_zooms_in_at_the_point_and_back_out() {
        let mut z = Zoom::default();
        z.toggle_at((40., 0.), FIT, VIEW);
        assert_eq!(z.scale, DOUBLE_CLICK_ZOOM);
        assert_eq!(z.offset, (-60., 0.));
        z.toggle_at((0., 0.), FIT, VIEW);
        assert_eq!(z, Zoom::default());
    }
}
