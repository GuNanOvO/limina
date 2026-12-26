//! Native Linux desktop notifications with offer actions and cancellable progress.

use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use zbus::zvariant::Value;

const PROGRESS_INTERVAL_MS: u64 = 250;

pub(crate) struct ProgressNotice {
    updates: mpsc::Sender<u8>,
    cancel: Option<oneshot::Sender<()>>,
    _task: JoinHandle<()>,
}

pub(crate) struct OfferNotice {
    cancel: Option<oneshot::Sender<()>>,
}

impl ProgressNotice {
    pub(crate) fn update(&self, percent: u8) {
        let _ = self.updates.try_send(percent);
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
    hints.insert("desktop-entry", Value::from("limina"));
    hints.insert("urgency", Value::from(urgency));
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
                    if event_id == id && action == "accept" {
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

pub(crate) fn notify_ready(title: String, body: String) {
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
                &(
                    "Limina",
                    0u32,
                    "emblem-ok-symbolic",
                    title,
                    body,
                    actions,
                    hints,
                    5000i32,
                ),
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
    let (update_tx, mut update_rx) = mpsc::channel::<u8>(4);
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
        let send = |replaces_id: u32, percent: u8| {
            let title = title.clone();
            let body = format!("{body} {percent}%");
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
            reply = send(0, percentage) => reply,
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
                    let Some(percent) = update else { break; };
                    let percent = percent.min(100);
                    if percent == percentage {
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
                    let reply = tokio::select! {
                        _ = &mut cancel_rx => break,
                        reply = send(id, percentage) => reply,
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
