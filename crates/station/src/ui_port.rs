//! [`UiPort`]: how the PRO-core tasks talk to the UI task.

use alloc::string::String;

use uimodel::{Model, Route, ToastKind};

use crate::{Shared, UiMsg};

/// The way to talk to the UI task.
#[derive(Clone, Copy)]
pub struct UiPort<'a> {
    shared: &'a Shared,
}

impl<'a> UiPort<'a> {
    /// A port on the shared channels.
    pub fn new(shared: &'a Shared) -> Self {
        Self { shared }
    }

    /// Make `route` the root screen.
    pub async fn go(&self, route: Route) {
        self.send(UiMsg::Go(route)).await;
    }

    /// Send a view-model update.
    pub async fn model(&self, model: Model) {
        self.send(UiMsg::Model(model)).await;
    }

    /// Show a toast.
    pub async fn toast(&self, kind: ToastKind, text: &str) {
        self.model(Model::Toast(kind, String::from(text))).await;
    }

    async fn send(&self, msg: UiMsg) {
        self.shared.send_ui(msg).await;
    }
}
