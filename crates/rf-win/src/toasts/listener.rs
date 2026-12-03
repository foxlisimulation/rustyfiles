//! The WinRT side of the notification list: a thread of its own (COM MTA, as the system sources of the control centre run; not the UI
//! thread, not the shell thread) that reads Windows' `UserNotificationListener`.
//!
//! [`watch`] is the open panel's: it reads the list at once and every [`super::POLL_EVERY`] until the returned [`Watch`] is dropped,
//! and tells its callback only when what it read differs from what it told last. It also does what the user asks of it: remove one
//! notification, clear the list. [`count_now`] is the closed bell's one-off read for the dot: it keeps nothing but a number.
//! [`watch_arrivals`] follows new notifications for Dock banners using only their identity, time and app metadata.
//!
//! The access is read with `GetAccessStatus()` and the list is read only when that says `Allowed`. The call that shows a consent
//! prompt is never made (see the notes in `super`). Every property of every item is read with its own error check: a program whose
//! package cannot be described (a known failure of this API for programs without identity) still shows, under its AppUserModelID.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::{NotificationKinds, UserNotification};
use windows::core::HSTRING;

use super::{Access, Fake, MAX_BODY, MAX_TITLE, REMOVE_ENV, RawAccess, RemoveWatch, Snapshot, Toast, access_of, fake_from_env, fake_toasts, now_unix, removal_enabled, take_turn, unix_from_ticks};
use crate::sysstatus::{Subscription, init_mta};

enum Msg {
    /// Read again now (the user opened the panel again, or a remove was made).
    Read,
    Remove(u32),
    Clear,
    Quit,
}

/// The open panel's reader. Dropping it ends the thread.
pub struct Watch {
    tx: Sender<Msg>,
    _end: Subscription,
}

impl Watch {
    /// The user clicked the small x of one notification.
    pub fn remove(&self, id: u32) {
        let _ = self.tx.send(Msg::Remove(id));
    }

    /// The user clicked "clear all".
    pub fn clear(&self) {
        let _ = self.tx.send(Msg::Clear);
    }

    /// Read now, without waiting for the next turn.
    pub fn refresh(&self) {
        let _ = self.tx.send(Msg::Read);
    }
}

/// Starts reading. `callback` runs on the reader's thread: with the first reading, then whenever a reading differs from the one
/// before. The texts in it are the user's: the receiver keeps them only while the panel is open.
pub fn watch(poll: Duration, callback: impl Fn(&Snapshot) + Send + 'static) -> Watch {
    let (tx, rx) = channel::<Msg>();
    let spawned = std::thread::Builder::new().name("rf-toasts".into()).spawn(move || {
        init_mta();
        let fake = fake_from_env();
        // (in the made-up mode Windows is not asked at all, so there is no listener to remove anything from)
        let listener = if fake.is_some() { None } else { UserNotificationListener::Current().ok() };
        let mut fake_list = matches!(fake, Some(Fake::Many | Fake::Arriving)).then(|| fake_toasts(now_unix()));
        // (the made-up list that grows: it begins with its first notification, the others arrive one at each poll)
        let mut to_arrive: Vec<Toast> = match (&mut fake_list, fake) {
            (Some(list), Some(Fake::Arriving)) => list.split_off(1),
            _ => Vec::new(),
        };
        let mut refused = false;
        // (removing is off in the real mode unless asked for: nobody has seen Windows obey it for a program without identity)
        let removal_on = removal_enabled(fake, std::env::var(REMOVE_ENV).ok().as_deref());
        let mut removal = RemoveWatch::default();
        let mut last: Option<Snapshot> = None;
        loop {
            let reading = match fake {
                Some(f) => Some(fake_snapshot(f, fake_list.as_deref().unwrap_or_default())),
                None => read(listener.as_ref()),
            };
            // (a reading that failed tells nobody and teaches nothing: see `take_turn`)
            if let Some(snap) = take_turn(reading, &mut removal, refused, removal_on, &mut last) {
                callback(snap);
            }
            // Wait for the next turn, or for what the user asks. Every way out of the wait reads again at once, so the panel shows
            // what Windows did with a click without waiting for the next turn.
            match rx.recv_timeout(poll) {
                Ok(Msg::Quit) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Msg::Read) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(list) = fake_list.as_mut()
                        && !to_arrive.is_empty()
                    {
                        list.push(to_arrive.remove(0));
                    }
                }
                Ok(Msg::Remove(id)) if removal_on => {
                    if let Some(list) = fake_list.as_mut() {
                        removal.asked([id]);
                        list.retain(|t| t.id != id);
                    } else if let Some(l) = &listener {
                        // (a documented call; it is made only as the answer to the user's own click)
                        removal.asked([id]);
                        if let Err(e) = l.RemoveNotification(id) {
                            log::warn!("notifications: RemoveNotification failed ({:#010x})", e.code().0);
                            refused = true;
                        }
                    }
                }
                Ok(Msg::Clear) if removal_on => {
                    let ids: Vec<u32> = last.iter().flat_map(|s| s.toasts.iter().map(|t| t.id)).collect();
                    removal.asked(ids.iter().copied());
                    if let Some(list) = fake_list.as_mut() {
                        list.clear();
                    } else if let Some(l) = &listener {
                        // One by one, the notifications that are listed. `ClearNotifications()` was tried first and FAILED on the
                        // user's machine (a program without package identity; seen in the log the first time "clear all" was
                        // pressed), and it would also clear what arrived after the list was read. Counts and the first error's
                        // number are logged, never a notification's text.
                        let mut first_error = None;
                        let failed = ids.iter().filter(|&&id| l.RemoveNotification(id).map_err(|e| first_error.get_or_insert(e.code().0)).is_err()).count();
                        if failed > 0 {
                            log::warn!("notifications: clear all removed {} of {}; first error {:#010x}", ids.len() - failed, ids.len(), first_error.unwrap_or(0));
                        } else {
                            log::info!("notifications: clear all removed {}", ids.len());
                        }
                        // (refused only when nothing at all could be removed: then the x and "clear all" are withdrawn)
                        refused = !ids.is_empty() && failed == ids.len();
                    }
                }
                // (the panel does not offer them when removing is off; a stray message does nothing)
                Ok(Msg::Remove(_) | Msg::Clear) => {}
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("notifications: the thread did not start: {e}");
    }
    let quit = tx.clone();
    Watch {
        tx,
        _end: Subscription::new(move || {
            let _ = quit.send(Msg::Quit);
        }),
    }
}

/// An app that posted a new Windows notification. Banner watchers read only app metadata for display and activation.
#[derive(Clone, PartialEq, Eq)]
pub struct Arrival {
    pub app_id: String,
    pub app: String,
}

/// A notification can update in place, keeping its ID but publishing a new creation time. Keep Windows' full timestamp precision.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ArrivalKey {
    created: i64,
    id: u32,
}

/// Ignore old arrivals after sleep, service interruptions or a delayed read. One poll sends at most the most recent arrivals in a burst.
const ARRIVAL_MAX_AGE_SECS: i64 = 15;
const ARRIVAL_HISTORY_LIMIT: usize = 512;
const ARRIVAL_BATCH_LIMIT: usize = 8;

#[derive(Default)]
struct ArrivalHistory {
    baselined: bool,
    seen: BTreeSet<ArrivalKey>,
    evicted_through: Option<ArrivalKey>,
}

impl ArrivalHistory {
    fn observe<T>(&mut self, access: Access, items: Option<Vec<(ArrivalKey, T)>>, oldest: i64) -> Vec<T> {
        if matches!(access, Access::Denied | Access::NotAsked) {
            *self = Self::default();
        }
        let Some(items) = items.filter(|_| access.may_read()) else { return Vec::new() };
        let announce = std::mem::replace(&mut self.baselined, true);
        self.seen.retain(|key| key.created >= oldest);
        let mut arrivals = BTreeMap::new();
        for (key, item) in items {
            if key.created < oldest || self.evicted_through.is_some_and(|through| key <= through) || !self.seen.insert(key) {
                continue;
            }
            if self.seen.len() > ARRIVAL_HISTORY_LIMIT {
                self.evicted_through = self.seen.pop_first();
            }
            if announce {
                arrivals.insert(key, item);
                if arrivals.len() > ARRIVAL_BATCH_LIMIT {
                    arrivals.pop_first();
                }
            }
        }
        arrivals.into_values().collect()
    }
}

/// Follows new Windows notifications until the returned subscription is dropped. Each read checks notification access. The first
/// successful reading, including after permission is restored, only establishes what was already there.
pub fn watch_arrivals(callback: impl Fn(Arrival) + Send + 'static) -> Subscription {
    if fake_from_env().is_some() {
        return Subscription::new(|| {});
    }
    let (stop, stopped) = channel::<()>();
    let spawned = std::thread::Builder::new().name("rf-toast-arrivals".into()).spawn(move || {
        init_mta();
        let mut listener = None;
        let mut last_access = None;
        let mut history = ArrivalHistory::default();
        loop {
            if listener.is_none() {
                listener = UserNotificationListener::Current().ok();
            }
            let access = listener.as_ref().map_or(Access::Unavailable, |l| access_of(raw_access(l)));
            if last_access != Some(access) {
                log::info!("notifications: Dock banner access is {access:?}");
                last_access = Some(access);
            }
            let items = if access.may_read() { listener.as_ref().and_then(arrival_items) } else { None };
            if access == Access::Unavailable || (access.may_read() && items.is_none()) {
                listener = None;
            }
            let oldest = (now_unix() + super::EPOCH_GAP_SECS - ARRIVAL_MAX_AGE_SECS) * 10_000_000;
            for item in history.observe(access, items, oldest) {
                let (app_id, app) = notification_app(&item);
                if !app_id.trim().is_empty() || !app.trim().is_empty() {
                    callback(Arrival { app_id, app });
                }
            }
            if !matches!(stopped.recv_timeout(super::POLL_EVERY), Err(RecvTimeoutError::Timeout)) {
                break;
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("notifications: the Dock banner reader did not start: {e}");
    }
    Subscription::new(move || {
        let _ = stop.send(());
    })
}

fn arrival_items(l: &UserNotificationListener) -> Option<Vec<(ArrivalKey, UserNotification)>> {
    let list = l.GetNotificationsAsync(NotificationKinds::Toast).ok()?.join().ok()?;
    let mut items = Vec::new();
    for i in 0..list.Size().ok()? {
        let item = list.GetAt(i).ok()?;
        if let (Ok(id), Ok(created)) = (item.Id(), item.CreationTime()) {
            items.push((ArrivalKey { created: created.UniversalTime, id }, item));
        }
    }
    Some(items)
}

/// The made-up reading of `RUSTYFILES_TOASTS_FAKE`.
fn fake_snapshot(f: Fake, list: &[Toast]) -> Snapshot {
    match f {
        Fake::Many | Fake::Arriving => Snapshot { access: Access::Granted, toasts: list.to_vec(), remove_refused: false },
        Fake::Empty => Snapshot::empty(Access::Granted),
        Fake::Denied => Snapshot::empty(Access::Denied),
        Fake::NotAsked => Snapshot::empty(Access::NotAsked),
    }
}

/// What Windows says about the user's choice. Never asks.
fn raw_access(l: &UserNotificationListener) -> RawAccess {
    match l.GetAccessStatus() {
        Ok(s) if s == UserNotificationListenerAccessStatus::Allowed => RawAccess::Allowed,
        Ok(s) if s == UserNotificationListenerAccessStatus::Denied => RawAccess::Denied,
        Ok(_) => RawAccess::Unspecified,
        Err(_) => RawAccess::Failed,
    }
}

/// One reading of the list. Blocks for the few milliseconds the call takes (this thread is not the UI's). `None` when the list could
/// not be had this time although access is granted (a passing error of Windows' notification service): that is not an empty list.
fn read(listener: Option<&UserNotificationListener>) -> Option<Snapshot> {
    let Some(l) = listener else { return Some(Snapshot::empty(Access::Unavailable)) };
    let access = access_of(raw_access(l));
    if !access.may_read() {
        return Some(Snapshot::empty(access));
    }
    let list = l.GetNotificationsAsync(NotificationKinds::Toast).ok().and_then(|op| op.join().ok())?;
    let n = list.Size().unwrap_or(0);
    let toasts = (0..n).filter_map(|i| list.GetAt(i).ok()).filter_map(|item| read_toast(&item)).collect();
    Some(Snapshot { access, toasts, remove_refused: false })
}

fn read_toast(n: &UserNotification) -> Option<Toast> {
    let id = n.Id().ok()?;
    // (0 = Windows did not say; the panel shows no age for it)
    let created = n.CreationTime().map(|t| unix_from_ticks(t.UniversalTime)).unwrap_or(0).max(0);
    let (app_id, app) = notification_app(n);
    let texts: Vec<String> = n
        .Notification()
        .and_then(|x| x.Visual())
        .and_then(|v| v.GetBinding(&HSTRING::from("ToastGeneric")))
        .and_then(|b| b.GetTextElements())
        .map(|elements| {
            let count = elements.Size().unwrap_or(0);
            (0..count).filter_map(|i| elements.GetAt(i).ok()).filter_map(|t| t.Text().ok()).map(|s| s.to_string()).collect()
        })
        .unwrap_or_default();
    // the first text of a toast is its title, the rest is the body
    let mut it = texts.into_iter();
    let title = cut(it.next().unwrap_or_default().trim(), MAX_TITLE);
    let body = cut(&it.collect::<Vec<_>>().join("\n"), MAX_BODY);
    Some(Toast { id, app_id, app, title, body, created })
}

fn notification_app(n: &UserNotification) -> (String, String) {
    let (app_id, mut app) = match n.AppInfo() {
        Ok(info) => (
            info.AppUserModelId().map(|s| s.to_string()).unwrap_or_default(),
            info.DisplayInfo().and_then(|d| d.DisplayName()).map(|s| s.to_string()).unwrap_or_default(),
        ),
        Err(_) => (String::new(), String::new()),
    };
    if app.trim().is_empty() {
        app = crate::sysstatus::media::app_name(&app_id);
    }
    (app_id, app)
}

fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The number of notifications in the list, for the bell's dot, read once on the calling thread (a worker; it starts COM as MTA).
/// `None` when the list cannot be read; `Some((access, n))` otherwise. The notifications themselves are dropped at once.
pub fn count_now() -> Option<(Access, usize)> {
    if let Some(f) = fake_from_env() {
        let s = fake_snapshot(f, &fake_toasts(now_unix()));
        return Some((s.access, s.toasts.len()));
    }
    init_mta();
    let l = UserNotificationListener::Current().ok()?;
    let access = access_of(raw_access(&l));
    if !access.may_read() {
        return Some((access, 0));
    }
    let list = l.GetNotificationsAsync(NotificationKinds::Toast).ok()?.join().ok()?;
    Some((access, list.Size().ok()? as usize))
}

#[cfg(test)]
mod tests {
    use super::{ARRIVAL_BATCH_LIMIT, ARRIVAL_HISTORY_LIMIT, Access, ArrivalHistory, ArrivalKey};

    fn item(id: u32, created: i64) -> (ArrivalKey, u32) {
        (ArrivalKey { id, created }, id)
    }

    #[test]
    fn the_first_allowed_read_is_only_a_baseline() {
        let mut history = ArrivalHistory::default();
        assert!(history.observe::<u32>(Access::NotAsked, None, 0).is_empty());
        assert!(history.observe(Access::Granted, Some(vec![item(1, 10)]), 0).is_empty());
        assert_eq!(history.observe(Access::Granted, Some(vec![item(1, 10), item(2, 20)]), 0), [2]);
    }

    #[test]
    fn revoking_access_rebaselines_on_regrant_but_failed_reads_preserve_history() {
        let mut history = ArrivalHistory::default();
        assert!(history.observe(Access::Granted, Some(vec![item(1, 10)]), 0).is_empty());
        assert!(history.observe::<u32>(Access::Granted, None, 0).is_empty());
        assert!(history.observe::<u32>(Access::Unavailable, None, 0).is_empty());
        assert_eq!(history.observe(Access::Granted, Some(vec![item(1, 10), item(2, 20)]), 0), [2]);
        assert!(history.observe(Access::Denied, Some(vec![item(3, 30)]), 0).is_empty());
        assert!(history.observe(Access::Granted, Some(vec![item(3, 30)]), 0).is_empty());
        assert_eq!(history.observe(Access::Granted, Some(vec![item(4, 40)]), 0), [4]);
    }

    #[test]
    fn replaces_an_id_at_a_new_creation_time_and_never_repeats_a_seen_item() {
        let mut history = ArrivalHistory::default();
        assert!(history.observe(Access::Granted, Some(vec![item(1, 10)]), 0).is_empty());
        assert_eq!(history.observe(Access::Granted, Some(vec![item(1, 11), item(1, 11)]), 0), [1]);
        assert!(history.observe::<u32>(Access::Granted, Some(Vec::new()), 0).is_empty());
        assert!(history.observe(Access::Granted, Some(vec![item(1, 10), item(1, 11)]), 0).is_empty());
    }

    #[test]
    fn ignores_stale_items_and_bounds_a_burst_without_replaying_it() {
        let mut history = ArrivalHistory::default();
        assert!(history.observe::<u32>(Access::Granted, Some(Vec::new()), 100).is_empty());
        assert!(history.observe(Access::Granted, Some(vec![item(1, 99)]), 100).is_empty());
        let count = ARRIVAL_HISTORY_LIMIT as u32 + 10;
        let items: Vec<_> = (1..=count).rev().map(|id| item(id, 100 + i64::from(id))).collect();
        assert_eq!(history.observe(Access::Granted, Some(items.clone()), 100), ((count - ARRIVAL_BATCH_LIMIT as u32 + 1)..=count).collect::<Vec<_>>());
        assert_eq!(history.seen.len(), ARRIVAL_HISTORY_LIMIT);
        assert!(history.observe(Access::Granted, Some(items), 100).is_empty());
    }
}
