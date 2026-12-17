//! Modern Standby (S0ix) aware presence state machine.
//!
//! [`PresenceTracker`] is pure data: the service control handler feeds it
//! lid / display / user-presence / session-lock notifications, the runtime
//! feeds it `ac_online` and a CPU-idle flag on every tick, and it answers with
//! a [`PresenceState`] plus a one-shot "re-apply EC state" flag.
//!
//! # Why a resume flag?
//!
//! On Intel Evo machines the laptop rarely does a classic S3 suspend. It goes
//! into S0ix Modern Standby instead: the display turns off, the lid may close,
//! and the EC firmware is free to reset fan mode / curve / shift to its own
//! defaults while the SoC idles. Windows may *not* send `ResumeAutomatic` for
//! S0ix exits, so we treat any of the following as "the EC may have been
//! reset under us, write everything again":
//!
//! * display `Off -> On`,
//! * lid `Closed -> Open`,
//! * `PBT_APMRESUMEAUTOMATIC`.

use msi_ec_protocol::PresenceState;

/// Combines OS presence signals into a [`PresenceState`].
///
/// Precedence (first match wins):
///
/// 1. `!lid_open && !display_on && !ac_online` -> [`PresenceState::BagGuard`]
/// 2. `session_locked` -> [`PresenceState::Locked`]
/// 3. `!display_on || !user_present` -> [`PresenceState::Away`]
/// 4. `cpu_idle` -> [`PresenceState::IdlePresent`], else [`PresenceState::Active`]
///
/// A docked clamshell (`!lid_open && display_on && ac_online`) is therefore a
/// normal, present desk setup, not Bag Guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceTracker {
    lid_open: bool,
    display_on: bool,
    user_present: bool,
    session_locked: bool,
    ac_online: bool,
    cpu_idle: bool,
    needs_resume_reapply: bool,
}

impl Default for PresenceTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PresenceTracker {
    /// Starts in the "user at an open laptop on AC" state; the OS sends the
    /// current lid / display / presence values right after registration.
    pub fn new() -> Self {
        Self {
            lid_open: true,
            display_on: true,
            user_present: true,
            session_locked: false,
            ac_online: true,
            cpu_idle: false,
            needs_resume_reapply: false,
        }
    }

    pub fn lid_open(&self) -> bool {
        self.lid_open
    }

    pub fn display_on(&self) -> bool {
        self.display_on
    }

    pub fn user_present(&self) -> bool {
        self.user_present
    }

    pub fn session_locked(&self) -> bool {
        self.session_locked
    }

    pub fn ac_online(&self) -> bool {
        self.ac_online
    }

    /// `GUID_LIDSWITCH_STATE_CHANGE`. `Closed -> Open` requests a re-apply.
    pub fn set_lid_open(&mut self, open: bool) {
        if open && !self.lid_open {
            self.needs_resume_reapply = true;
        }
        self.lid_open = open;
    }

    /// `GUID_CONSOLE_DISPLAY_STATE` (callers should map *dimmed* to on).
    /// `Off -> On` requests a re-apply.
    pub fn set_display_on(&mut self, on: bool) {
        if on && !self.display_on {
            self.needs_resume_reapply = true;
        }
        self.display_on = on;
    }

    /// `GUID_SESSION_USER_PRESENCE` / `GUID_GLOBAL_USER_PRESENCE`.
    pub fn set_user_present(&mut self, present: bool) {
        self.user_present = present;
    }

    /// `WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`.
    pub fn set_session_locked(&mut self, locked: bool) {
        self.session_locked = locked;
    }

    pub fn set_ac_online(&mut self, online: bool) {
        self.ac_online = online;
    }

    /// Whether CPU load is below the policy's low-load threshold.
    pub fn set_cpu_idle(&mut self, idle: bool) {
        self.cpu_idle = idle;
    }

    /// `PBT_APMRESUMEAUTOMATIC` (classic S3/S4 resume, sometimes S0ix exit).
    pub fn on_resume_automatic(&mut self) {
        self.needs_resume_reapply = true;
    }

    pub fn needs_resume_reapply(&self) -> bool {
        self.needs_resume_reapply
    }

    /// Returns the pending re-apply flag and clears it.
    pub fn take_resume_reapply(&mut self) -> bool {
        std::mem::take(&mut self.needs_resume_reapply)
    }

    /// The current presence classification. See the type docs for precedence.
    pub fn state(&self) -> PresenceState {
        if !self.lid_open && !self.display_on && !self.ac_online {
            PresenceState::BagGuard
        } else if self.session_locked {
            PresenceState::Locked
        } else if !self.display_on || !self.user_present {
            PresenceState::Away
        } else if self.cpu_idle {
            PresenceState::IdlePresent
        } else {
            PresenceState::Active
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_active_without_pending_reapply() {
        let t = PresenceTracker::new();
        assert_eq!(t.state(), PresenceState::Active);
        assert!(!t.needs_resume_reapply());
        let mut idle = t.clone();
        idle.set_cpu_idle(true);
        assert_eq!(idle.state(), PresenceState::IdlePresent);
    }

    #[test]
    fn bag_guard_requires_lid_closed_display_off_and_battery() {
        let mut t = PresenceTracker::new();
        t.set_ac_online(false);
        t.set_lid_open(false);
        t.set_display_on(false);
        assert_eq!(t.state(), PresenceState::BagGuard);
        // Bag guard beats lock and presence.
        t.set_session_locked(true);
        t.set_user_present(false);
        assert_eq!(t.state(), PresenceState::BagGuard);
        // Plugging in leaves bag guard.
        t.set_ac_online(true);
        assert_eq!(t.state(), PresenceState::Locked);
    }

    #[test]
    fn docked_clamshell_is_not_bag_guard() {
        let mut t = PresenceTracker::new();
        t.set_lid_open(false);
        t.set_display_on(true);
        t.set_ac_online(true);
        assert_eq!(t.state(), PresenceState::Active);
        t.set_cpu_idle(true);
        assert_eq!(t.state(), PresenceState::IdlePresent);
        // Docked, external monitor asleep, on AC: away, still not bag guard.
        t.set_display_on(false);
        assert_eq!(t.state(), PresenceState::Away);
        // Clamshell with an external display on battery: not bag guard either.
        t.set_display_on(true);
        t.set_ac_online(false);
        assert_ne!(t.state(), PresenceState::BagGuard);
    }

    #[test]
    fn s0ix_resume_triggers_reapply_once() {
        let mut t = PresenceTracker::new();
        // Enter Modern Standby: display off, lid closed.
        t.set_display_on(false);
        t.set_lid_open(false);
        assert!(
            !t.needs_resume_reapply(),
            "entering standby must not trigger"
        );
        // Exit: lid opens, display comes back.
        t.set_lid_open(true);
        assert!(t.needs_resume_reapply());
        t.set_display_on(true);
        assert!(t.take_resume_reapply());
        assert!(!t.take_resume_reapply(), "flag is one-shot");

        // Display-only S0ix exit (lid stayed open).
        t.set_display_on(false);
        t.set_display_on(true);
        assert!(t.take_resume_reapply());

        // Repeated "on" notifications don't re-trigger.
        t.set_display_on(true);
        t.set_lid_open(true);
        assert!(!t.needs_resume_reapply());

        // ResumeAutomatic always triggers.
        t.on_resume_automatic();
        assert!(t.take_resume_reapply());
    }

    #[test]
    fn lock_unlock_and_away() {
        let mut t = PresenceTracker::new();
        t.set_session_locked(true);
        assert_eq!(t.state(), PresenceState::Locked);
        // Locked takes precedence over away.
        t.set_user_present(false);
        assert_eq!(t.state(), PresenceState::Locked);
        t.set_session_locked(false);
        assert_eq!(t.state(), PresenceState::Away);
        t.set_user_present(true);
        assert_eq!(t.state(), PresenceState::Active);
        t.set_display_on(false);
        assert_eq!(t.state(), PresenceState::Away);
        assert!(!t.needs_resume_reapply());
    }
}
