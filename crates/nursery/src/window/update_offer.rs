//! The app update the window offers (`$.view.update`): its toast, the app
//! menu's Restart to Update and Check for Updates… items, installing it and
//! restarting, and the result of a check the user asked for
//! (`$.view.update_check`).

use std::path::PathBuf;

use anyhow::Context as _;
use gpui_kit::*;

use super::WindowView;
use super::keys::{self, AppMenuState, UpdateMenu};
use crate::update;

/// A verified update the window offers.
pub(super) struct UpdateOffer {
    /// The running bundle it replaces.
    bundle: PathBuf,
    pub(super) staged: update::Staged,
    pub(super) state: UpdateState,
    /// The user closed its toast (`dismiss_update`). Kept while the same
    /// build is offered again; a newer build, a restart or Check for
    /// Updates… shows the toast again. The app menu's Restart to Update
    /// item stays either way.
    pub(super) dismissed: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum UpdateState {
    Ready,
    Installing,
    /// The install failed (the old bundle stays); retrying is allowed.
    Failed(String),
}

/// A check the user asked for (Check for Updates…) and its result.
#[derive(Debug, PartialEq)]
pub(super) enum UpdateCheck {
    Checking,
    /// Nothing newer than the running version (`0.1.<N>`).
    UpToDate(String),
    Failed(String),
}

impl WindowView {
    /// Tells `checker` whenever the window becomes active, and enables
    /// Check for Updates… (which asks it to check at once).
    pub fn watch_updates(&mut self, checker: update::Checker, cx: &mut Context<Self>) {
        self.update_checker = Some(checker);
        self.update_changed(cx);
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
        // A check the user asked for found it: its toast says so.
        let asked = self.update_check.take().is_some();
        self.update = Some(UpdateOffer {
            bundle,
            staged,
            state: UpdateState::Ready,
            dismissed: dismissed && !asked,
        });
        self.update_changed(cx);
    }

    /// The update thread's report: a verified update is offered (for
    /// `bundle`); the result of Check for Updates… is shown in its toast.
    pub fn update_reported(
        &mut self,
        bundle: PathBuf,
        report: update::Report,
        cx: &mut Context<Self>,
    ) {
        match report {
            update::Report::Ready(staged) => return self.offer_update(bundle, staged, cx),
            update::Report::UpToDate { version } => match &mut self.update {
                // The offered build is still the newest: show it again.
                Some(offer) => {
                    offer.dismissed = false;
                    self.update_check = None;
                }
                None => self.update_check = Some(UpdateCheck::UpToDate(version)),
            },
            update::Report::Failed(e) => {
                eprintln!("nursery: check for updates: {e}");
                self.update_check = Some(UpdateCheck::Failed(e));
            }
        }
        self.update_changed(cx);
    }

    /// Check for Updates…: asks the update thread to check at once. Its
    /// result comes as [`Self::update_reported`].
    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.update_check == Some(UpdateCheck::Checking) {
            return;
        }
        let Some(checker) = &self.update_checker else {
            return;
        };
        self.update_check = if checker.check_now() {
            Some(UpdateCheck::Checking)
        } else {
            Some(UpdateCheck::Failed("the update thread stopped".into()))
        };
        self.update_changed(cx);
    }

    /// Installs the offered update and restarts: replaces the bundle on a
    /// background thread, then opens the new one and quits. On failure the
    /// old bundle stays and the toast says why (shown again if it was
    /// closed).
    pub(super) fn apply_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("apply_update: no update is ready", cx);
        };
        if offer.state == UpdateState::Installing {
            return;
        }
        offer.state = UpdateState::Installing;
        offer.dismissed = false;
        let (bundle, staged) = (offer.bundle.clone(), offer.staged.clone());
        self.update_check = None;
        self.update_changed(cx);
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
                    v.update_changed(cx);
                }
            });
        })
        .detach();
    }

    /// Hides the update toast (`dismiss_update`): the result of Check for
    /// Updates… when it shows one, else the offered build's.
    pub(super) fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.update_check,
            Some(UpdateCheck::UpToDate(_) | UpdateCheck::Failed(_))
        ) {
            self.update_check = None;
            return self.update_changed(cx);
        }
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("dismiss_update: no update is offered", cx);
        };
        offer.dismissed = true;
        self.update_changed(cx);
    }

    /// The app menu's update items now.
    pub(super) fn app_menu_state(&self) -> AppMenuState {
        AppMenuState {
            update: match &self.update {
                None => UpdateMenu::None,
                Some(u) if u.state == UpdateState::Installing => UpdateMenu::Installing,
                Some(u) => UpdateMenu::Ready(u.staged.version.clone()),
            },
            can_check: self.update_checker.is_some(),
            checking: self.update_check == Some(UpdateCheck::Checking),
        }
    }

    /// Whether the app menu's Restart to Update item runs now.
    pub(super) fn can_apply_update(&self) -> bool {
        self.update
            .as_ref()
            .is_some_and(|u| u.state != UpdateState::Installing)
    }

    /// Whether Check for Updates… runs now: a release app bundle, no check
    /// running, no install running.
    pub(super) fn can_check_for_updates(&self) -> bool {
        let state = self.app_menu_state();
        state.can_check && !state.checking && state.update != UpdateMenu::Installing
    }

    /// The offer or check changed: `$.view`, the app menu and the window.
    pub(super) fn update_changed(&mut self, cx: &mut Context<Self>) {
        self.compose();
        keys::set_app_menu_state(self.app_menu_state(), &self.definition, cx);
        cx.notify();
    }
}
