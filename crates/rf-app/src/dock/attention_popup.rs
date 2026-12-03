//! A clickable banner for a background window that flashed its taskbar button. Windows still draws and handles its own toasts.

use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::channel::oneshot;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::*;
use rf_win::dock::layout::{self, Rect};
use rf_win::dock::{attention, island, panel as geo, spring, winops::WinRef};
use rf_win::switcher::activate::{self, Win32Ops};
use windows::Win32::UI::Shell::{QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState};

use super::host::{self, MonId};
use super::{look::Palette, panel_parts::Look, popup_win};
use crate::t;

const SIZE: (f32, f32) = (312.0, 64.0);
const MARGIN: f32 = 12.0;
const SLIDE_FOR: Duration = Duration::from_millis(220);
const VISIBLE_FOR: Duration = Duration::from_secs(6);

#[derive(Clone, Copy)]
struct Popup {
    handle: WindowHandle<Banner>,
    hwnd: isize,
}

struct Host {
    _events: Task<()>,
    popup: Option<Popup>,
    dismiss: Option<oneshot::Sender<()>>,
}

impl Global for Host {}

pub(super) fn start(cx: &mut App) {
    let mut events = super::task_feed::subscribe_attention();
    let task = cx.spawn(async move |cx| {
        // A banner keeps its target until it closes, even when a second app flashes while the user is clicking it.
        while let Some(win) = events.next().await {
            if !cx.update(|cx| available(win, cx)) {
                continue;
            }
            let name = cx.background_executor().spawn(async move { app_name(win) }).await;
            let Some((popup, rect, dismissed)) = cx.update(|cx| prepare(win, name, cx)) else { continue };
            // Draw the new contents before uncovering the window, just as the tray tooltip does.
            let _ = popup.handle.update(cx, |_, window, _| window.refresh());
            cx.background_executor().timer(Duration::from_millis(17)).await;
            let ready = cx.update(|cx| available(win, cx) && cx.try_global::<Host>().is_some_and(|h| h.dismiss.is_some()));
            let accepting_notifications = ready && unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| state == QUNS_ACCEPTS_NOTIFICATIONS);
            if accepting_notifications && geo::show_at(popup.hwnd, rect) {
                let _ = popup.handle.update(cx, |view, _, cx| {
                    view.shown_at = Some(Instant::now());
                    cx.notify();
                });
                let timeout = cx.background_executor().timer(VISIBLE_FOR);
                let _ = futures::future::select(dismissed, std::pin::pin!(timeout)).await;
                geo::hide(popup.hwnd);
            }
            cx.update(|cx| {
                cx.global_mut::<Host>().dismiss = None;
                let _ = popup.handle.update(cx, |view, _, cx| {
                    *view = Banner::default();
                    cx.notify();
                });
            });
        }
    });
    cx.set_global(Host { _events: task, popup: None, dismiss: None });
}

pub(super) fn window_ids(cx: &App) -> Vec<WindowId> {
    cx.try_global::<Host>().and_then(|h| h.popup).map(|p| p.handle.window_id()).into_iter().collect()
}

pub(super) fn dismiss(cx: &mut App) {
    if cx.has_global::<Host>()
        && let Some(dismiss) = cx.global_mut::<Host>().dismiss.take()
    {
        let _ = dismiss.send(());
    }
}

pub(super) fn shutdown(cx: &mut App) {
    if cx.has_global::<Host>()
        && let Some(popup) = cx.remove_global::<Host>().popup
    {
        let _ = popup.handle.update(cx, |_, window, _| window.remove_window());
    }
}

fn available(win: WinRef, cx: &App) -> bool {
    win.pid != std::process::id() && !host::any_fullscreen(cx) && attention::wants(win.hwnd) && win.is_still()
}

/// Only the executable's name/description is read. A window title can contain chat or document text.
fn app_name(win: WinRef) -> Option<String> {
    let exe = rf_win::tasklist::process_exe_path(win.pid)?;
    rf_win::pe::info(&exe).and_then(|i| i.product.or(i.description)).or_else(|| exe.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
}

fn prepare(win: WinRef, name: Option<String>, cx: &mut App) -> Option<(Popup, Rect, oneshot::Receiver<()>)> {
    if !available(win, cx) {
        return None;
    }
    let (scale, work) = host::home_work(cx)?;
    let rect = placement(work, scale)?;
    let popup = if let Some(popup) = cx.global::<Host>().popup {
        popup
    } else {
        let display = cx.primary_display().map(|d| d.id());
        let handle = popup_win::open_hidden(SIZE, display, rect, scale, dismiss, |_, _| Banner::default(), cx)?;
        let hwnd = handle.update(cx, |_, window, _| crate::look::window::hwnd_of(window)).ok()?;
        if let Err(e) = island::make_popup(hwnd) {
            log::debug!("dock: could not style the attention banner: {e:#}");
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            return None;
        }
        let popup = Popup { handle, hwnd };
        cx.global_mut::<Host>().popup = Some(popup);
        popup
    };
    let dark = host::env_on(MonId::HOME, cx).dark;
    popup.handle
        .update(cx, |view, _, cx| {
            view.win = Some(win);
            view.name = name.map(SharedString::from);
            view.dark = dark;
            cx.notify();
        })
        .ok()?;
    let (dismiss, dismissed) = oneshot::channel();
    cx.global_mut::<Host>().dismiss = Some(dismiss);
    Some((popup, rect, dismissed))
}

/// Place the banner in the upper-right of the primary monitor's work area.
fn placement(work: Rect, scale: f32) -> Option<Rect> {
    let gap = layout::px(MARGIN, scale);
    let width = layout::px(SIZE.0, scale).min(work.width() - 2 * gap);
    let height = layout::px(SIZE.1, scale).min(work.height() - 2 * gap);
    (width > 0 && height > 0).then(|| Rect::from_xywh(work.right - gap - width, work.top + gap, width, height))
}

fn slide_offset(elapsed: Duration, height: f32) -> f32 {
    let progress = elapsed.as_secs_f32() / SLIDE_FOR.as_secs_f32();
    -height * (1.0 - spring::curve(progress))
}

#[derive(Default)]
struct Banner {
    win: Option<WinRef>,
    name: Option<SharedString>,
    dark: bool,
    shown_at: Option<Instant>,
}

impl Banner {
    fn open(&mut self, cx: &mut Context<Self>) {
        let Some(win) = self.win.take() else { return };
        dismiss(cx);
        // Activation can wait for a minimized app to restore. Revalidate ownership immediately before doing it.
        cx.background_executor()
            .spawn(async move {
                if win.is_still() {
                    activate::activate(&mut Win32Ops, win.hwnd);
                }
            })
            .detach();
    }
}

impl Render for Banner {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.win.is_none() {
            return div().size_full().into_any_element();
        }
        let elapsed = self.shown_at.map_or(Duration::ZERO, |start| start.elapsed());
        let offset = if elapsed < SLIDE_FOR && crate::settings::animations() {
            if self.shown_at.is_some() {
                window.request_animation_frame();
            }
            slide_offset(elapsed, f32::from(window.viewport_size().height))
        } else {
            0.0
        };
        let look = Look::of(Palette { mix: if self.dark { 0.0 } else { 1.0 } });
        let fill = crate::glass_watch::dock_panel_fill(look.dark, true);
        let card = h_flex()
            .id("dock-attention-banner")
            .absolute()
            .left_0()
            .top(px(offset))
            .size_full()
            .rounded(px(12.0))
            .border_1()
            .border_color(look.pal.separator().hsla())
            .bg(fill)
            .px(px(12.0))
            .gap(px(10.0))
            .items_center()
            .cursor_pointer()
            .hover(move |s| s.border_color(look.accent))
            .child(
                div()
                    .size(px(32.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(look.accent)
                    .child(Icon::new(L::Bell).size(px(16.0)).text_color(look.on_accent)),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(look.pal.text().hsla())
                            .child(self.name.clone().unwrap_or_else(|| t!("Uygulama bildirim gönderdi").into())),
                    )
                    .child(div().truncate().text_size(px(12.0)).text_color(look.pal.text_secondary().hsla()).child(t!("Uygulamayı açmak için tıklayın"))),
            )
            .on_click(cx.listener(|this, _, _, cx| this.open(cx)));
        // Clip the slide to the popup so it cannot appear on a monitor above this one.
        div().relative().size_full().overflow_hidden().child(card).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Duration, Rect, SLIDE_FOR, placement, slide_offset};

    #[test]
    fn the_banner_respects_the_work_area_and_dpi() {
        let work = Rect::new(-1920, 32, -40, 1080);
        assert_eq!(placement(work, 1.5), Some(Rect::from_xywh(-526, 50, 468, 96)));
        let narrow = Rect::new(0, 0, 260, 160);
        assert_eq!(placement(narrow, 1.0), Some(Rect::from_xywh(12, 12, 236, 64)));
    }

    #[test]
    fn the_card_slides_down_and_stops_at_its_resting_place() {
        assert_eq!(slide_offset(Duration::ZERO, 64.0), -64.0);
        let partway = slide_offset(SLIDE_FOR / 2, 64.0);
        assert!(partway > -64.0 && partway < 0.0);
        assert_eq!(slide_offset(SLIDE_FOR, 64.0), 0.0);
        assert_eq!(slide_offset(SLIDE_FOR * 2, 64.0), 0.0);
    }
}
