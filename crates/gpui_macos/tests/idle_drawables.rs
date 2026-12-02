//! `harness = false`: AppKit creates windows and draws their frames on the main thread, which
//! libtest never runs a test on.
//!
//! A window that opted in gives back the spare drawables of its `CAMetalLayer` after a second
//! without a frame, once and not again until it presents another, and keeps its drawable size and
//! its contents (the layer's image queue, which holds the frame on screen) through it.
//!
//! The window is never shown, and the layer's contents are a `CAImageQueue`, not pixels: what this
//! test can see of "the window keeps showing its frame" is that the contents are never nil. That the
//! presented frame's pixels are untouched by a trim is
//! `trimming_the_idle_drawables_leaves_the_presented_frame_as_it_was` in gpui_apple, which reads the
//! presented drawable's texture back.
#![cfg(target_os = "macos")]

use std::{ffi::c_void, time::Duration};

use cocoa::foundation::NSSize;
use gpui::{
    App, AsyncApp, Bounds, Context, Render, Window, WindowBounds, WindowHandle, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use gpui_macos::{MacPlatform, idle_drawable_trims};
use objc::{msg_send, runtime::Object, sel, sel_impl};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
mod support;

struct Flip(u32);

impl Render for Flip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(if self.0 % 2 == 0 { rgb(0x2060c0) } else { rgb(0xc06020) })
    }
}

fn layer_of(window: &Window) -> *mut Object {
    let handle = HasWindowHandle::window_handle(window).unwrap();
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        panic!("not an AppKit window");
    };
    unsafe {
        let view: *mut Object = appkit.ns_view.as_ptr().cast();
        msg_send![view, layer]
    }
}

fn contents(cx: &mut AsyncApp, window: WindowHandle<Flip>) -> *mut c_void {
    cx.update(|cx| {
        window
            .update(cx, |_, window, _| unsafe { msg_send![layer_of(window), contents] })
            .unwrap()
    })
}

/// The pool is given back and the layer is asked for a drawable at the window's size again, so a
/// size the trim left at 1x1 would show as a tiny drawable.
fn assert_layer_at_window_size(cx: &mut AsyncApp, window: WindowHandle<Flip>) {
    cx.update(|cx| {
        window
            .update(cx, |_, window, _| unsafe {
                let drawable: NSSize = msg_send![layer_of(window), drawableSize];
                let content = window.viewport_size();
                let scale = window.scale_factor() as f64;
                assert_eq!(drawable.width, f64::from(content.width) * scale);
                assert_eq!(drawable.height, f64::from(content.height) * scale);
            })
            .unwrap()
    });
}

async fn present_frames(cx: &mut AsyncApp, window: WindowHandle<Flip>, count: u32) {
    for _ in 0..count {
        cx.update(|cx| {
            window
                .update(cx, |flip, _, cx| {
                    flip.0 += 1;
                    cx.notify();
                })
                .unwrap();
            // The window is never shown, so no display link steps it: draw by hand, which presents
            // as a step does.
            cx.update_window(window.into(), |_, window, cx| {
                window.draw(cx).clear(cx);
                window.present_if_needed();
            })
            .unwrap();
        });
        cx.background_executor().timer(Duration::from_millis(40)).await;
    }
}

fn main() {
    gpui::Application::with_platform(support::hidden(MacPlatform::new(false))).run(|cx: &mut App| {
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(640.0), px(400.0)),
                        cx,
                    ))),
                    focus: false,
                    ..Default::default()
                },
                |_, cx| cx.new(|_| Flip(0)),
            )
            .unwrap();

        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let trims = idle_drawable_trims();

            // Off by default: a window that never asked keeps its pool however long it is quiet.
            present_frames(cx, window, 6).await;
            let shown = contents(cx, window);
            assert!(!shown.is_null(), "no frame was presented: the test does not exercise the layer");
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            assert_eq!(idle_drawable_trims(), trims, "a window that did not opt in was trimmed");
            assert_eq!(contents(cx, window), shown);

            // On: the first second of quiet after a burst trims once.
            cx.update(|cx| window.update(cx, |_, window, _| window.set_release_idle_drawables(true)).unwrap());
            present_frames(cx, window, 6).await;
            let shown = contents(cx, window);
            assert!(!shown.is_null());
            assert_eq!(idle_drawable_trims(), trims, "trimmed while frames were being presented");
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            assert_eq!(idle_drawable_trims(), trims + 1);
            assert_eq!(
                contents(cx, window),
                shown,
                "the window did not keep showing the frame it last presented"
            );
            assert_layer_at_window_size(cx, window);

            // And no more while it stays idle: nothing is waiting on a timer.
            cx.background_executor().timer(Duration::from_millis(2500)).await;
            assert_eq!(idle_drawable_trims(), trims + 1, "an idle window was trimmed again");

            // The next frame asks for a drawable at the window's size again.
            present_frames(cx, window, 2).await;
            let next = contents(cx, window);
            assert!(!next.is_null());
            assert_layer_at_window_size(cx, window);
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            assert_eq!(idle_drawable_trims(), trims + 2, "the next burst was not trimmed");
            assert_eq!(contents(cx, window), next);

            // Off again: a burst whose check was already queued does not trim.
            present_frames(cx, window, 2).await;
            cx.update(|cx| window.update(cx, |_, window, _| window.set_release_idle_drawables(false)).unwrap());
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            assert_eq!(idle_drawable_trims(), trims + 2);

            println!("idle_drawables: ok");
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}
