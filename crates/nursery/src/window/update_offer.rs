//! The app update the window offers (`$.view.update`): its toast,
//! installing it and restarting.

use std::path::PathBuf;

use anyhow::Context as _;
use gpui_kit::*;

use super::WindowView;
use crate::update;

/// A verified update the window offers.
pub(super) struct UpdateOffer {
    /// The running bundle it replaces.
    bundle: PathBuf,
    pub(super) staged: update::Staged,
    pub(super) state: UpdateState,
    /// The user closed its toast (`dismiss_update`). Kept while the same
    /// build is offered again; a newer build or a restart shows the toast
    /// again. The sidebar notice stays either way.
    pub(super) dismissed: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum UpdateState {
    Ready,
    Installing,
    /// The install failed (the old bundle stays); retrying is allowed.
    Failed(String),
}

impl WindowView {
    /// Tells `checker` whenever the window becomes active.
    pub fn watch_updates(&mut self, checker: update::Checker) {
        self.update_checker = Some(checker);
    }

    /// Offers a verified update of `bundle` (`$.view.update`), with its
    /// toast unless the user dismissed it for this build. Nothing is
    /// installed until the user runs `apply_update`.
    pub fn offer_update(
        &mut self,
        bundle: PathBuf,
        staged: update::Staged,
        cx: &mut Context<Self>,
    ) {
        if self
            .update
            .as_ref()
            .is_some_and(|u| u.state == UpdateState::Installing)
        {
            return;
        }
        let dismissed = self
            .update
            .as_ref()
            .is_some_and(|u| u.dismissed && u.staged.build == staged.build);
        self.update = Some(UpdateOffer {
            bundle,
            staged,
            state: UpdateState::Ready,
            dismissed,
        });
        self.compose();
        cx.notify();
    }

    /// Installs the offered update and restarts: replaces the bundle on a
    /// background thread, then opens the new one and quits. On failure the
    /// old bundle stays and the notice says why.
    pub(super) fn apply_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("apply_update: no update is ready", cx);
        };
        if offer.state == UpdateState::Installing {
            return;
        }
        offer.state = UpdateState::Installing;
        let (bundle, staged) = (offer.bundle.clone(), offer.staged.clone());
        self.compose();
        cx.notify();
        let task = cx.background_spawn(async move {
            update::install(&bundle, &staged)?;
            update::relaunch(&bundle).context("installed; quit and open nursery again")
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |v, cx| match result {
                Ok(()) => cx.quit(),
                Err(e) => {
                    eprintln!("nursery: update: {e:#}");
                    if let Some(u) = &mut v.update {
                        u.state = UpdateState::Failed(format!("{e:#}"));
                    }
                    v.compose();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Hides the update toast for the offered build (`dismiss_update`).
    pub(super) fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("dismiss_update: no update is offered", cx);
        };
        offer.dismissed = true;
        self.compose();
        cx.notify();
    }
}
