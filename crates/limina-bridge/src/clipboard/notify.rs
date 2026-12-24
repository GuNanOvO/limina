//! Native Linux progress notification with a cancellable action.

use futures_util::StreamExt;
use std::collections::HashMap;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zbus::zvariant::Value;

pub(crate) struct ProgressNotice {
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

pub(crate) struct OfferNotice {
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl Drop for OfferNotice {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.task.abort();
    }
}

impl Drop for ProgressNotice {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.task.abort();
    }
}

pub(crate) fn spawn_offer(
    title: String,
    body: String,
    on_accept: impl FnOnce() + Send + 'static,
    on_decline: impl FnOnce() + Send + 'static,
) -> OfferNotice {
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let Ok(connection) = zbus::Connection::session().await else {
            return;
        };
        let Ok(proxy) = zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        else {
            return;
        };
        let Ok(mut actions) = proxy.receive_signal("ActionInvoked").await else {
            return;
        };
        let hints: HashMap<&str, Value<'_>> = HashMap::new();
        let actions_list = vec![
            "accept".to_owned(),
            "Accept".to_owned(),
            "decline".to_owned(),
            "Decline".to_owned(),
        ];
        let reply = proxy
            .call_method(
                "Notify",
                &(
                    "Limina",
                    0u32,
                    "document-save",
                    title,
                    body,
                    actions_list,
                    hints,
                    120_000i32,
                ),
            )
            .await;
        let Ok(reply) = reply else {
            return;
        };
        let Ok(id) = reply.body().deserialize::<u32>() else {
            return;
        };
        let mut accept_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_accept));
        let mut decline_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_decline));
        loop {
            tokio::select! {
                _ = &mut cancel_rx => break,
                message = actions.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, action)) = message.body().deserialize::<(u32, String)>() else {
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
            }
        }
        let _ = proxy.call_method("CloseNotification", &(id,)).await;
    });
    OfferNotice {
        cancel: Some(cancel_tx),
        task,
    }
}

pub(crate) fn notify_ready(title: String, body: String) {
    tokio::spawn(async move {
        let Ok(connection) = zbus::Connection::session().await else {
            return;
        };
        let Ok(proxy) = zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        else {
            return;
        };
        let hints: HashMap<&str, Value<'_>> = HashMap::new();
        let actions: Vec<String> = Vec::new();
        let _ = proxy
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
            .await;
    });
}

pub(crate) fn spawn<F>(title: String, body: String, on_cancel: F) -> ProgressNotice
where
    F: FnOnce() + Send + 'static,
{
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let Ok(connection) = zbus::Connection::session().await else {
            return;
        };
        let Ok(proxy) = zbus::Proxy::new(
            &connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        else {
            return;
        };
        let Ok(mut actions) = proxy.receive_signal("ActionInvoked").await else {
            return;
        };
        let hints: HashMap<&str, Value<'_>> = HashMap::new();
        let actions_list = vec!["cancel".to_owned(), "Cancel".to_owned()];
        let reply = proxy
            .call_method(
                "Notify",
                &(
                    "Limina",
                    0u32,
                    "document-save",
                    title,
                    body,
                    actions_list,
                    hints,
                    5000i32,
                ),
            )
            .await;
        let Ok(reply) = reply else {
            return;
        };
        let Ok(id) = reply.body().deserialize::<u32>() else {
            return;
        };
        let mut cancel_cb: Option<Box<dyn FnOnce() + Send>> = Some(Box::new(on_cancel));
        loop {
            tokio::select! {
                _ = &mut cancel_rx => break,
                message = actions.next() => {
                    let Some(message) = message else { break; };
                    let Ok((event_id, action)) = message.body().deserialize::<(u32, String)>() else {
                        continue;
                    };
                    if event_id == id && action == "cancel" {
                        if let Some(callback) = cancel_cb.take() {
                            callback();
                        }
                        break;
                    }
                }
            }
        }
        let _ = proxy.call_method("CloseNotification", &(id,)).await;
    });
    ProgressNotice {
        cancel: Some(cancel_tx),
        task,
    }
}
