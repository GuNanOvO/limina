//! Native Linux desktop notifications with offer actions and cancellable progress.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use futures_util::StreamExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use zbus::zvariant::Value;

const PROGRESS_INTERVAL_MS: u64 = 250;
const SAVED_NOTICE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
struct ProgressUpdate {
    percent: u8,
    bytes_per_second: Option<u64>,
}

fn progress_body(base: &str, percent: u8, bytes_per_second: Option<u64>) -> String {
    match bytes_per_second.filter(|rate| *rate > 0) {
        Some(rate) => format!(
            "{base} {percent}% · {}/s",
            limina_clipboard::pending::format_size(rate)
        ),
        None => format!("{base} {percent}%"),
    }
}

pub(crate) fn card_marker_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|dir| {
            PathBuf::from(dir)
                .join("limina")
                .join("clipboard-card.active")
        })
}

pub(crate) fn card_active() -> bool {
    let Some(path) = card_marker_path() else {
        return false;
    };
    let live = std::fs::read_to_string(&path)
        .ok()
        .and_then(|contents| contents.trim().parse::<u32>().ok())
        .filter(|pid| *pid != 0)
        .is_some_and(|pid| {
            #[cfg(target_os = "linux")]
            {
                std::path::Path::new("/proc").join(pid.to_string()).exists()
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = pid;
                false
            }
        });
    if !live {
        let _ = std::fs::remove_file(&path);
    }
    live
}

pub(crate) struct ProgressNotice {
    updates: mpsc::Sender<ProgressUpdate>,
    cancel: Option<oneshot::Sender<()>>,
    _task: JoinHandle<()>,
}

pub(crate) struct OfferNotice {
    cancel: Option<oneshot::Sender<()>>,
}

impl ProgressNotice {
    pub(crate) fn update(&self, percent: u8, bytes_per_second: Option<u64>) {
        let _ = self.updates.try_send(ProgressUpdate {
            percent,
            bytes_per_second,
        });
    }
}

impl Drop for OfferNotice {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

impl Drop for ProgressNotice {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

fn base_hints(urgency: u8) -> HashMap<&'static str, Value<'static>> {
    let mut hints = HashMap::new();
    hints.insert("desktop-entry", Value::from("limina-agent"));
    hints.insert("urgency", Value::from(urgency));
    hints.insert("resident", Value::from(true));
    hints.insert("category", Value::from("transfer"));
    hints
}

fn progress_hints(percent: u8) -> HashMap<&'static str, Value<'static>> {
    let mut hints = base_hints(1);
    hints.insert("value", Value::from(i32::from(percent.min(100))));
    hints
}

pub(crate) fn spawn_offer(
    title: String,
    body: String,
    on_accept: impl FnOnce() + Send + 'static,
    on_decline: impl FnOnce() + Send + 'static,
) -> OfferNotice {
    spawn_offer_inner(title, body, on_accept, on_decline, false)
}

pub(crate) fn spawn_direct_offer(
    title: String,
    body: String,
    on_accept: impl FnOnce() + Send + 'static,
    on_decline: impl FnOnce() + Send + 'static,
) -> OfferNotice {
    spawn_offer_inner(title, body, on_accept, on_decline, true)
}

fn spawn_offer_inner(
    title: String,
    body: String,
    on_accept: impl FnOnce() + Send + 'static,
    on_decline: impl FnOnce() + Send + 'static,
    force: bool,
) -> OfferNotice {
    if notice_suppressed(force, card_active()) {
        return OfferNotice { cancel: None };
    }
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    drop(tokio::spawn(async move {
        let connection = match zbus::Connection::session().await {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let proxy = match zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut actions = match proxy.receive_signal("ActionInvoked").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut closed = match proxy.receive_signal("NotificationClosed").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let hints = base_hints(1);
        let actions_list = vec![
            "default".to_owned(),
            "Receive".to_owned(),
            "accept".to_owned(),
            "Accept".to_owned(),
            "decline".to_owned(),
            "Decline".to_owned(),
        ];
        let params = (
            "Limina",
            0u32,
            "document-save",
            title,
            body,
            actions_list,
            hints,
            0i32,
        );
        let reply = tokio::select! {
            _ = &mut cancel_rx => return,
            reply = proxy.call_method("Notify", &params) => reply,
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let id = match reply.body().deserialize::<u32>() {
            Ok(id) => id,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut accept_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_accept));
        let mut decline_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_decline));
        let mut still_open = true;
        loop {
            tokio::select! {
                biased;
                message = actions.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, action)) = message.body().deserialize::<(u32, String)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid action signal");
                        continue;
                    };
                    if event_id == id && (action == "accept" || action == "default") {
                        if let Some(callback) = accept_cb.take() {
                            callback();
                        }
                        break;
                    }
                    if event_id == id && action == "decline" {
                        if let Some(callback) = decline_cb.take() {
                            callback();
                        }
                        break;
                    }
                }
                message = closed.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, _reason)) = message.body().deserialize::<(u32, u32)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid closed signal");
                        continue;
                    };
                    if event_id == id {
                        still_open = false;
                        break;
                    }
                }
                _ = &mut cancel_rx => break,
            }
        }
        if still_open {
            let close = tokio::time::timeout(
                Duration::from_secs(1),
                proxy.call_method("CloseNotification", &(id,)),
            )
            .await;
            match close {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("limina-bridge: desktop notification failed: {err}"),
                Err(_) => eprintln!("limina-bridge: desktop notification failed: close timed out"),
            }
        }
    }));
    OfferNotice {
        cancel: Some(cancel_tx),
    }
}

fn open_folder(folder: &Path) {
    let result = std::process::Command::new("xdg-open")
        .arg(folder)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(err) = result {
        eprintln!("limina-bridge: open folder failed: {err}");
    }
}

pub(crate) fn spawn_saved(title: String, body: String, folder: PathBuf) {
    drop(tokio::spawn(async move {
        let connection = match zbus::Connection::session().await {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let proxy = match zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut actions = match proxy.receive_signal("ActionInvoked").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut closed = match proxy.receive_signal("NotificationClosed").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let hints = base_hints(1);
        let actions_list = vec!["open".to_owned(), "Open Folder".to_owned()];
        let params = (
            "Limina",
            0u32,
            "emblem-ok-symbolic",
            title,
            body,
            actions_list,
            hints,
            0i32,
        );
        let reply = match proxy.call_method("Notify", &params).await {
            Ok(reply) => reply,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let id = match reply.body().deserialize::<u32>() {
            Ok(id) => id,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut still_open = true;
        let deadline = tokio::time::Instant::now() + SAVED_NOTICE_TIMEOUT;
        loop {
            tokio::select! {
                biased;
                message = actions.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, action)) = message.body().deserialize::<(u32, String)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid action signal");
                        continue;
                    };
                    if event_id == id && (action == "open" || action == "default") {
                        open_folder(&folder);
                        still_open = false;
                        break;
                    }
                }
                message = closed.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, _reason)) = message.body().deserialize::<(u32, u32)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid closed signal");
                        continue;
                    };
                    if event_id == id {
                        still_open = false;
                        break;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if still_open {
            let close = tokio::time::timeout(
                Duration::from_secs(1),
                proxy.call_method("CloseNotification", &(id,)),
            )
            .await;
            match close {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("limina-bridge: desktop notification failed: {err}"),
                Err(_) => eprintln!("limina-bridge: desktop notification failed: close timed out"),
            }
        }
    }));
}

pub(crate) fn notify_ready(title: String, body: String) {
    notify_with_icon(title, body, "emblem-ok-symbolic", true);
}

pub(crate) fn notify_error(title: String, body: String) {
    notify_with_icon(title, body, "dialog-warning", true);
}

pub(crate) fn notify_direct_error(title: String, body: String) {
    notify_with_icon(title, body, "dialog-warning", false);
}

fn notice_suppressed(force: bool, card_active: bool) -> bool {
    !force && card_active
}

fn notify_with_icon(title: String, body: String, icon: &'static str, gate: bool) {
    if notice_suppressed(!gate, card_active()) {
        return;
    }
    tokio::spawn(async move {
        let connection = match zbus::Connection::session().await {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let proxy = match zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let hints = base_hints(1);
        let actions: Vec<String> = Vec::new();
        if let Err(err) = proxy
            .call_method(
                "Notify",
                &("Limina", 0u32, icon, title, body, actions, hints, 5000i32),
            )
            .await
        {
            eprintln!("limina-bridge: desktop notification failed: {err}");
        }
    });
}

pub(crate) fn spawn<F>(title: String, body: String, on_cancel: F) -> ProgressNotice
where
    F: FnOnce() + Send + 'static,
{
    spawn_inner(title, body, on_cancel, false)
}

pub(crate) fn spawn_direct<F>(title: String, body: String, on_cancel: F) -> ProgressNotice
where
    F: FnOnce() + Send + 'static,
{
    spawn_inner(title, body, on_cancel, true)
}

fn spawn_inner<F>(title: String, body: String, on_cancel: F, force: bool) -> ProgressNotice
where
    F: FnOnce() + Send + 'static,
{
    if notice_suppressed(force, card_active()) {
        return ProgressNotice {
            updates: mpsc::channel(1).0,
            cancel: None,
            _task: tokio::spawn(async {}),
        };
    }
    let (update_tx, mut update_rx) = mpsc::channel::<ProgressUpdate>(4);
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let connection = match zbus::Connection::session().await {
            Ok(connection) => connection,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let proxy = match zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(proxy) => proxy,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut actions = match proxy.receive_signal("ActionInvoked").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut closed = match proxy.receive_signal("NotificationClosed").await {
            Ok(stream) => stream,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let actions_list = vec!["cancel".to_owned(), "Cancel".to_owned()];
        let mut percentage = 0u8;
        let mut bytes_per_second: Option<u64> = None;
        let send = |replaces_id: u32, percent: u8, bytes_per_second: Option<u64>| {
            let title = title.clone();
            let body = progress_body(&body, percent, bytes_per_second);
            let actions_list = actions_list.clone();
            let hints = progress_hints(percent);
            let proxy = &proxy;
            async move {
                proxy
                    .call_method(
                        "Notify",
                        &(
                            "Limina",
                            replaces_id,
                            "document-save",
                            title,
                            body,
                            actions_list,
                            hints,
                            0i32,
                        ),
                    )
                    .await
            }
        };
        let reply = tokio::select! {
            _ = &mut cancel_rx => return,
            reply = send(0, percentage, bytes_per_second) => reply,
        };
        let reply = match reply {
            Ok(reply) => reply,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut id = match reply.body().deserialize::<u32>() {
            Ok(id) => id,
            Err(err) => {
                eprintln!("limina-bridge: desktop notification failed: {err}");
                return;
            }
        };
        let mut cancel_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_cancel));
        let mut last_update = tokio::time::Instant::now();
        let mut still_open = true;
        loop {
            tokio::select! {
                biased;
                message = actions.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, action)) = message.body().deserialize::<(u32, String)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid action signal");
                        continue;
                    };
                    if event_id == id && action == "cancel" {
                        if let Some(callback) = cancel_cb.take() {
                            callback();
                        }
                        break;
                    }
                }
                message = closed.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, _reason)) = message.body().deserialize::<(u32, u32)>() else {
                        eprintln!("limina-bridge: desktop notification failed: invalid closed signal");
                        continue;
                    };
                    if event_id == id {
                        still_open = false;
                        break;
                    }
                }
                _ = &mut cancel_rx => break,
                update = update_rx.recv() => {
                    let Some(update) = update else { break; };
                    let percent = update.percent.min(100);
                    let rate = update.bytes_per_second.filter(|rate| *rate > 0);
                    if percent == percentage && rate == bytes_per_second {
                        continue;
                    }
                    let now = tokio::time::Instant::now();
                    if percent < 100
                        && now.duration_since(last_update).as_millis()
                            < u128::from(PROGRESS_INTERVAL_MS)
                    {
                        continue;
                    }
                    last_update = now;
                    percentage = percent;
                    bytes_per_second = rate;
                    let reply = tokio::select! {
                        _ = &mut cancel_rx => break,
                        reply = send(id, percentage, bytes_per_second) => reply,
                    };
                    match reply {
                        Ok(reply) => match reply.body().deserialize::<u32>() {
                            Ok(new_id) => id = new_id,
                            Err(err) => {
                                eprintln!("limina-bridge: desktop notification failed: {err}");
                            }
                        },
                        Err(err) => {
                            eprintln!("limina-bridge: desktop notification failed: {err}");
                        }
                    }
                }
            }
        }
        if still_open {
            let close = tokio::time::timeout(
                Duration::from_secs(1),
                proxy.call_method("CloseNotification", &(id,)),
            )
            .await;
            match close {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => eprintln!("limina-bridge: desktop notification failed: {err}"),
                Err(_) => eprintln!("limina-bridge: desktop notification failed: close timed out"),
            }
        }
    });
    ProgressNotice {
        updates: update_tx,
        cancel: Some(cancel_tx),
        _task: task,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_notifications_bypass_active_clipboard_card_gate() {
        assert!(notice_suppressed(false, true));
        assert!(!notice_suppressed(true, true));
        assert!(!notice_suppressed(false, false));
        assert_eq!(SAVED_NOTICE_TIMEOUT, Duration::from_secs(10));
    }
}
