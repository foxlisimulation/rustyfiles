//! Clickable Dock banners for background windows, tray notices and Windows notifications.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use futures::channel::{mpsc, oneshot};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::*;
use rf_win::apps::App as AppEntry;
use rf_win::dock::layout::{self, Rect};
use rf_win::dock::{Launch, PinnedApp, attention, identity, island, launch, model, panel as geo, spring, startapps, winops::WinRef};
use rf_win::sysstatus::Subscription;
use rf_win::tasklist::Task as AppWindow;
use rf_win::toasts::listener::{self, Arrival};
use rf_win::switcher::activate::{self, Win32Ops};
use windows::Win32::UI::Shell::{QUNS_ACCEPTS_NOTIFICATIONS, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::host::{self, MonId};
use super::tray_feed::{self, TrayNotification, TrayNotificationKind};
use super::{look::Palette, panel_parts::Look, popup_win};
use crate::t;

const SIZE: (f32, f32) = (312.0, 64.0);
const MARGIN: f32 = 12.0;
const SLIDE_FOR: Duration = Duration::from_millis(220);
const VISIBLE_FOR: Duration = Duration::from_secs(6);
const FRESH_FOR: Duration = Duration::from_secs(15);
const DUPLICATE_FOR: Duration = Duration::from_secs(4);

enum Signal {
    Flash(WinRef),
    Tray(TrayNotification),
    Windows(Arrival),
    Preview,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Flash,
    TrayBalloon,
    TrayFlash,
    TrayBadge,
    Windows,
    Preview,
}

impl Signal {
    fn source(&self) -> Source {
        match self {
            Self::Flash(_) => Source::Flash,
            Self::Tray(n) => match n.kind {
                TrayNotificationKind::Balloon => Source::TrayBalloon,
                TrayNotificationKind::Flash => Source::TrayFlash,
                TrayNotificationKind::Badge => Source::TrayBadge,
            },
            Self::Windows(_) => Source::Windows,
            Self::Preview => Source::Preview,
        }
    }
}

enum Target {
    Window(WinRef),
    Tray(TrayNotification),
    Pin(PinnedApp),
    App { entry: AppEntry, program: Option<PathBuf> },
    Preview,
}

struct Notice {
    target: Target,
    name: Option<String>,
    key: String,
}

#[derive(Clone, Copy)]
struct Popup {
    handle: WindowHandle<Banner>,
    hwnd: isize,
}

struct Host {
    _events: Task<()>,
    _windows_notices: Subscription,
    previews: mpsc::Sender<(Signal, Instant)>,
    popup: Option<Popup>,
    dismiss: Option<oneshot::Sender<()>>,
}

impl Global for Host {}

pub(super) fn start(cx: &mut App) {
    log::info!("dock banner: listening for taskbar, tray and Windows signals");
    let flashes = super::task_feed::subscribe_attention().map(|f| (Signal::Flash(f.win), f.received));
    let tray = tray_feed::subscribe_notifications().map(|n| {
        let received = n.received;
        (Signal::Tray(n), received)
    });
    let (tx, windows) = mpsc::channel(8);
    let tx = RefCell::new(tx);
    let watch = listener::watch_arrivals(move |n| {
        let _ = tx.borrow_mut().try_send((Signal::Windows(n), Instant::now()));
    });
    let (previews, preview_events) = mpsc::channel(1);
    let mut events = stream::select(stream::select(flashes, tray), stream::select(windows, preview_events));
    let task = cx.spawn(async move |cx| {
        let mut recent = HashMap::new();
        // A banner keeps its target until it closes, even when a second app flashes while the user is clicking it.
        while let Some((signal, received)) = events.next().await {
            let source = signal.source();
            log::debug!("dock banner: received {source:?}");
            if received.elapsed() > FRESH_FOR {
                log::debug!("dock banner: {source:?} expired in the queue");
                continue;
            }
            if cx.update(|cx| host::any_fullscreen(cx)) {
                log::debug!("dock banner: {source:?} suppressed by a full-screen app");
                continue;
            }
            let pins = if matches!(&signal, Signal::Windows(_)) {
                cx.update(|cx| host::middle_island_on(MonId::HOME, cx).map(|island| island.read(cx).pins().to_vec()).unwrap_or_default())
            } else {
                Vec::new()
            };
            let resolved = if source == Source::Preview {
                Some(Notice { target: Target::Preview, name: Some(t!("Bildirim önizlemesi").to_string()), key: String::new() })
            } else {
                cx.background_executor().spawn(async move { resolve(signal, &pins) }).await
            };
            let Some(notice) = resolved else {
                log::debug!("dock banner: {source:?} has no eligible target");
                continue;
            };
            let preview = source == Source::Preview;
            if received.elapsed() > FRESH_FOR || (!preview && duplicate(&mut recent, &notice.key, source, received)) {
                log::debug!("dock banner: {source:?} expired or duplicates a banner");
                continue;
            }
            if !preview && !accepting_notifications(source) {
                continue;
            }
            let key = notice.key.clone();
            let Some((popup, rect, dismissed)) = cx.update(|cx| prepare(notice, cx)) else {
                log::warn!("dock banner: could not prepare {source:?} window");
                continue;
            };
            // Draw the new contents before uncovering the window, just as the tray tooltip does.
            let _ = popup.handle.update(cx, |_, window, _| window.refresh());
            cx.background_executor().timer(Duration::from_millis(17)).await;
            let ready = cx.update(|cx| {
                !host::any_fullscreen(cx)
                    && cx.try_global::<Host>().is_some_and(|h| h.dismiss.is_some())
                    && popup.handle.update(cx, |view, _, _| !matches!(view.target, Some(Target::Window(win)) if !flash_is_current(win))).unwrap_or(false)
            });
            if ready && geo::show_at(popup.hwnd, rect) {
                log::info!("dock banner: shown {source:?}");
                if !preview {
                    recent.insert(key, (source, received));
                }
                let _ = popup.handle.update(cx, |view, window, cx| {
                    view.shown_at = Some(Instant::now());
                    window.refresh();
                    cx.notify();
                });
                let timeout = cx.background_executor().timer(VISIBLE_FOR);
                let _ = futures::future::select(dismissed, std::pin::pin!(timeout)).await;
                geo::hide(popup.hwnd);
            } else if ready {
                log::warn!("dock banner: Windows could not show the {source:?} window");
            } else {
                log::debug!("dock banner: {source:?} cancelled before display");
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
    cx.set_global(Host { _events: task, _windows_notices: watch, previews, popup: None, dismiss: None });
}

pub(super) fn preview(cx: &mut App) {
    dismiss(cx);
    if cx.has_global::<Host>() {
        let _ = cx.global_mut::<Host>().previews.try_send((Signal::Preview, Instant::now()));
    }
}

fn accepting_notifications(source: Source) -> bool {
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) if state == QUNS_ACCEPTS_NOTIFICATIONS => true,
        Ok(state) => {
            log::debug!("dock banner: Windows suppressed {source:?} (state {})", state.0);
            false
        }
        Err(err) => {
            log::warn!("dock banner: could not query Windows notification state for {source:?}: {err}");
            false
        }
    }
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

fn same_window(win: WinRef) -> bool {
    WinRef::of(win.hwnd) == Some(win)
}

fn flash_is_current(win: WinRef) -> bool {
    win.pid != std::process::id() && attention::wants(win.hwnd) && same_window(win)
}

fn requires_exact_id(id: &str) -> bool {
    model::looks_packaged(id) || model::is_web_app(id)
}

fn pin_for_windows_app<'a>(pins: &'a [PinnedApp], id: &str, program: Option<&Path>) -> Option<&'a PinnedApp> {
    if let Some(pin) = pins.iter().find(|pin| pin.aumid.as_deref() == Some(id)) {
        return Some(pin);
    }
    if requires_exact_id(id) {
        return None;
    }
    let program = program.map(|path| path.to_string_lossy().to_lowercase());
    let mut candidates = pins.iter().filter(|pin| {
        pin.aumid.as_deref().is_none_or(|pin_id| !requires_exact_id(pin_id))
            && pin.exe.as_deref().is_some_and(|exe| exe == id || Some(exe) == program.as_deref())
    });
    let pin = candidates.next()?;
    candidates.next().is_none().then_some(pin)
}

fn visible_pin(pin: &PinnedApp) -> Option<WinRef> {
    let groups = identity::running_groups();
    if let Some(id) = pin.aumid.as_deref() {
        let exact = groups.iter().filter(|(key, _)| key == id).find_map(|(_, tasks)| visible_window(tasks));
        if exact.is_some() || requires_exact_id(id) {
            return exact;
        }
    }
    groups
        .into_iter()
        .filter(|(key, tasks)| model::pin_matches(pin, key, tasks))
        .find_map(|(_, tasks)| visible_window(&tasks))
}

fn visible_windows_app(entry: &AppEntry, program: Option<&Path>) -> Option<WinRef> {
    let id = entry.id.to_lowercase();
    let groups = identity::running_groups();
    let exact = groups.iter().filter(|(key, _)| key == &id).find_map(|(_, tasks)| visible_window(tasks));
    exact.or_else(|| {
        let path = program.filter(|_| !requires_exact_id(&id))?.to_string_lossy().to_lowercase();
        let same_program = |exe: &Path| exe.to_string_lossy().to_lowercase() == path;
        groups.iter()
            .filter(|(key, tasks)| {
                !requires_exact_id(key)
                    && tasks.iter().any(|task| task.exe.as_deref().is_some_and(same_program) || task.relaunch.as_ref().is_some_and(|r| same_program(&r.program)))
            })
            .find_map(|(_, tasks)| visible_window(tasks))
    })
}

fn visible_window(tasks: &[AppWindow]) -> Option<WinRef> {
    tasks.iter().map(|t| WinRef { hwnd: t.hwnd, pid: t.pid }).find(WinRef::is_still)
}

fn visible_owner(pid: u32) -> Option<WinRef> {
    rf_win::tasklist::tasks().into_iter().filter(|t| t.pid == pid).map(|t| WinRef { hwnd: t.hwnd, pid }).find(WinRef::is_still)
}

fn notice_key(program: Option<&Path>, fallback: impl FnOnce() -> String) -> String {
    program.map(|path| path.to_string_lossy().to_lowercase()).unwrap_or_else(fallback)
}

fn duplicate(recent: &mut HashMap<String, (Source, Instant)>, key: &str, source: Source, received: Instant) -> bool {
    recent.retain(|_, (_, previous)| received.saturating_duration_since(*previous) <= DUPLICATE_FOR);
    recent.get(key).is_some_and(|(other, previous)| {
        *other != source && received.max(*previous).duration_since(received.min(*previous)) <= DUPLICATE_FOR
    })
}

fn resolve_windows(arrival: Arrival, pins: &[PinnedApp]) -> Option<Notice> {
    let id = arrival.app_id.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let entry = AppEntry { id, name: arrival.app };
    let id = entry.id.to_lowercase();
    let pin = pin_for_windows_app(pins, &id, None);
    let program = if requires_exact_id(&id) {
        None
    } else if let Some(pin) = pin {
        pin.exe.as_deref().map(PathBuf::from)
    } else {
        startapps::location(&entry).filter(|path| path.is_absolute() && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
    };
    let key = notice_key(program.as_deref(), || id.clone());
    if let Some(pin) = pin.or_else(|| pin_for_windows_app(pins, &id, program.as_deref())) {
        return Some(Notice { target: Target::Pin(pin.clone()), name: Some(pin.name.clone()), key });
    }
    let name = (!entry.name.trim().is_empty()).then(|| entry.name.clone());
    Some(Notice { target: Target::App { entry, program }, name, key })
}

fn resolve(signal: Signal, pins: &[PinnedApp]) -> Option<Notice> {
    let source = signal.source();
    let (owner, target) = match signal {
        Signal::Flash(win) if flash_is_current(win) => (win, Target::Window(win)),
        Signal::Tray(tray) => (tray.owner, Target::Tray(tray)),
        Signal::Windows(arrival) => return resolve_windows(arrival, pins),
        Signal::Flash(_) | Signal::Preview => return None,
    };
    if owner.pid == std::process::id() || !same_window(owner) {
        return None;
    }
    // An app can have a visible or minimized window and still ask for attention. Drop inferred tray activity while the user is in it.
    if matches!(source, Source::TrayFlash | Source::TrayBadge)
        && WinRef::of(unsafe { GetForegroundWindow() }.0 as isize).is_some_and(|front| front.pid == owner.pid)
    {
        return None;
    }
    // A hidden window still identifies a real process. Its executable is enough for the name; don't inspect window/chat titles.
    let path = rf_win::tasklist::process_exe_path(owner.pid);
    let tray_exe = match &target {
        Target::Tray(tray) if !tray.owner_exe.is_empty() => Some(Path::new(&tray.owner_exe)),
        _ => None,
    };
    let name = path.as_deref().and_then(|exe| rf_win::pe::info(exe).and_then(|i| i.product.or(i.description)))
        .or_else(|| path.as_deref().or(tray_exe).and_then(Path::file_stem).map(|stem| stem.to_string_lossy().into_owned()));
    let key = identity::process_aumid(owner.pid).map(|id| id.to_lowercase()).unwrap_or_else(|| notice_key(path.as_deref(), || format!("pid:{}", owner.pid)));
    Some(Notice { target, name, key })
}

fn prepare(notice: Notice, cx: &mut App) -> Option<(Popup, Rect, oneshot::Receiver<()>)> {
    if host::any_fullscreen(cx) {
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
            view.target = Some(notice.target);
            view.name = notice.name.map(SharedString::from);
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
    target: Option<Target>,
    name: Option<SharedString>,
    dark: bool,
    shown_at: Option<Instant>,
}

impl Banner {
    fn open(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target.take() else { return };
        dismiss(cx);
        if matches!(target, Target::Preview) {
            rf_win::look::win::allow_any_foreground();
            super::actions::run_rustyfiles(vec!["--settings=dock".to_string()]);
            return;
        }
        // The tray callback can delegate foreground permission from this input handler to the owner.
        if let Target::Tray(tray) = &target
            && tray_feed::open_notification(tray)
        {
            return;
        }
        cx.background_executor()
            .spawn(async move {
                let result = match target {
                    Target::Window(win) => open_owner(win),
                    Target::Tray(tray) => open_owner(tray.owner),
                    Target::Pin(pin) => {
                        if let Some(win) = visible_pin(&pin) {
                            activate::activate(&mut Win32Ops, win.hwnd);
                            Ok(())
                        } else {
                            launch::start(&pin.launch)
                        }
                    }
                    Target::App { entry, program } => {
                        if let Some(win) = visible_windows_app(&entry, program.as_deref()) {
                            activate::activate(&mut Win32Ops, win.hwnd);
                            Ok(())
                        } else {
                            startapps::launch(&entry)
                        }
                    }
                    Target::Preview => Ok(()),
                };
                if result.is_err() {
                    log::debug!("dock: could not open the notification's application");
                }
            })
            .detach();
    }
}

fn open_owner(owner: WinRef) -> anyhow::Result<()> {
    if !same_window(owner) {
        return Ok(());
    }
    if let Some(win) = Some(owner).filter(WinRef::is_still).or_else(|| visible_owner(owner.pid)) {
        activate::activate(&mut Win32Ops, win.hwnd);
        return Ok(());
    }
    // A tray callback window can be hidden by design. Open its running program the same way as the saved Dock launcher.
    if let Some(path) = rf_win::tasklist::process_exe_path(owner.pid).filter(|_| same_window(owner)) {
        launch::start(&Launch::Exe { path, args: String::new() })?;
    }
    Ok(())
}

impl Render for Banner {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.target.is_none() {
            return div().size_full().into_any_element();
        }
        let offset = self.shown_at.filter(|_| crate::settings::animations()).map_or(0.0, |start| {
            let elapsed = start.elapsed();
            if elapsed < SLIDE_FOR {
                window.request_animation_frame();
            }
            slide_offset(elapsed, f32::from(window.viewport_size().height))
        });
        let hint = if matches!(self.target, Some(Target::Preview)) {
            t!("Dock ayarlarını açmak için tıklayın")
        } else {
            t!("Uygulamayı açmak için tıklayın")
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
                    .child(div().truncate().text_size(px(12.0)).text_color(look.pal.text_secondary().hsla()).child(hint)),
            )
            .on_click(cx.listener(|this, _, _, cx| this.open(cx)));
        // Clip the slide to the popup so it cannot appear on a monitor above this one.
        div().relative().size_full().overflow_hidden().child(card).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Arrival, Duration, Instant, Launch, Path, PinnedApp, Rect, SLIDE_FOR, Source, Target, duplicate, notice_key, pin_for_windows_app, placement, resolve_windows, slide_offset};
    use rf_win::dock::IconSource;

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

    #[test]
    fn a_notification_matches_the_pinned_application_by_identity() {
        let path = Path::new(r"C:\Apps\Messenger.exe");
        let pin = PinnedApp {
            name: "Messenger".into(),
            aumid: Some("vendor.messenger".into()),
            exe: Some(path.to_string_lossy().to_lowercase()),
            launch: Launch::Exe { path: path.into(), args: String::new() },
            icon: IconSource::File(path.into()),
        };
        let pins = std::slice::from_ref(&pin);
        let notice = resolve_windows(Arrival { app_id: "Vendor.Messenger".into(), app: "New name".into() }, pins).unwrap();
        assert!(matches!(notice.target, Target::Pin(_)));
        assert_eq!(notice.key, notice_key(Some(path), String::new));
        assert_eq!(pin_for_windows_app(pins, "another-desktop-id", Some(path)), Some(&pin));
        assert!(pin_for_windows_app(pins, "vendor.suite_123!OtherApp", Some(path)).is_none());
        assert!(pin_for_windows_app(pins, "chrome._crx_other", Some(path)).is_none());
        assert!(pin_for_windows_app(&[pin.clone(), pin], "another-desktop-id", Some(path)).is_none());
    }

    #[test]
    fn an_unpinned_windows_app_keeps_its_own_activation_identity() {
        let notice = resolve_windows(Arrival { app_id: "Vendor.Suite_123!App".into(), app: "Vendor Suite".into() }, &[]).unwrap();
        assert!(matches!(notice.target, Target::App { entry, program: None } if entry.id == "Vendor.Suite_123!App"));
        assert_eq!(notice.name.as_deref(), Some("Vendor Suite"));
        assert_eq!(notice.key, "vendor.suite_123!app");
    }

    #[test]
    fn close_cross_source_duplicates_are_filtered_but_distinct_arrivals_stay() {
        let now = Instant::now();
        let mut recent = [("chat".into(), (Source::TrayFlash, now))].into();
        assert!(duplicate(&mut recent, "chat", Source::Windows, now + Duration::from_secs(1)));
        assert!(!duplicate(&mut recent, "chat", Source::TrayFlash, now + Duration::from_secs(1)));
        assert!(!duplicate(&mut recent, "mail", Source::Windows, now + Duration::from_secs(1)));
        assert!(!duplicate(&mut recent, "chat", Source::Windows, now + Duration::from_secs(5)));
    }
}
