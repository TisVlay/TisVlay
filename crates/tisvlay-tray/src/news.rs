//! What the tray tells the user of each TV's automation: once when it
//! becomes unreachable or unresponsive, and nothing more until it has
//! left that state.
//!
//! This is the memory behind that. It is fed every view the tray builds
//! and answers with what to show and what to take back; showing is the
//! notifier's.

use std::collections::HashMap;

use tisvlay_protocol::payload::Automation;
use uuid::Uuid;

use crate::state::{TvView, View};

/// What to do about one TV's notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum News {
    /// Say that the TV is now in `state`, in place of what was said
    /// before.
    Tell {
        tv: Uuid,
        name: String,
        state: Automation,
    },
    /// What was said no longer holds: take it back.
    Withdraw(Uuid),
}

/// One TV, as followed since the tray first saw it in the daemon's
/// current lifetime.
#[derive(Debug)]
struct Followed {
    /// Its automation in the last view.
    last: Automation,
    /// It has been connected since the tray first saw it. Until then the
    /// daemon is still finding out about it: a TV in standby when the
    /// daemon starts doesn't answer its first dials, and that isn't news.
    seen_connected: bool,
    /// The stay in a state that wants a look began from `automated`: a
    /// state reached while paused or unmanaged, or found at first sight,
    /// isn't told.
    from_automated: bool,
    /// What the user was last told, for as long as it holds.
    told: Option<Automation>,
}

/// The tray's memory of what it has said of each TV's automation.
#[derive(Debug, Default)]
pub(crate) struct AutomationNews {
    tvs: HashMap<Uuid, Followed>,
}

/// The two states the user is told of.
fn wants_a_look(automation: Automation) -> bool {
    matches!(
        automation,
        Automation::Unreachable | Automation::Unresponsive
    )
}

/// Whether a TV in a state that wants a look is past the point where it
/// may still right itself at once. An unreachable TV is told of once its
/// link is down with no dial in flight and nothing of the PC's own
/// missing: a dropped link is redialed at once, and the redial that
/// connects is no news, while a TV waiting for the PC's network or its
/// adapter is the PC's side, which passes by itself each time the PC
/// wakes. The link and the automation arrive on keys of their own, in
/// either order, so a link still read as connected is one not heard from
/// yet.
fn settled(tv: &TvView) -> bool {
    match tv.automation {
        Automation::Unreachable => !tv.connected && !tv.reconnecting && tv.waiting_for.is_none(),
        _ => true,
    }
}

impl AutomationNews {
    /// Take in a view, and answer with what it changes. Only a daemon
    /// whose state has all arrived is followed: when it goes, or a TV
    /// does, what was said of it is taken back, and what is found when
    /// it returns is a first sight again.
    pub(crate) fn observe(&mut self, view: &View) -> Vec<News> {
        let mut news = Vec::new();
        let following = view.daemon_alive && view.daemon_hydrated && view.daemon_mismatch.is_none();
        self.tvs.retain(|id, followed| {
            let keep = following && view.tvs.contains_key(id);
            if !keep && followed.told.is_some() {
                news.push(News::Withdraw(*id));
            }
            keep
        });
        if !following {
            return news;
        }
        for (id, tv) in &view.tvs {
            let now = tv.automation;
            let Some(followed) = self.tvs.get_mut(id) else {
                self.tvs.insert(
                    *id,
                    Followed {
                        last: now,
                        seen_connected: tv.connected,
                        from_automated: false,
                        told: None,
                    },
                );
                continue;
            };
            if wants_a_look(now) {
                if !wants_a_look(followed.last) {
                    followed.from_automated =
                        followed.last == Automation::Automated && followed.seen_connected;
                }
                if followed.from_automated && followed.told != Some(now) && settled(tv) {
                    followed.told = Some(now);
                    news.push(News::Tell {
                        tv: *id,
                        name: tv.name.clone(),
                        state: now,
                    });
                }
            } else {
                followed.from_automated = false;
                if followed.told.take().is_some() {
                    news.push(News::Withdraw(*id));
                }
            }
            followed.seen_connected |= tv.connected;
            followed.last = now;
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tisvlay_protocol::payload::LinkWait;

    const DEN: Uuid = Uuid::from_u128(1);

    fn tv(automation: Automation) -> TvView {
        TvView {
            name: "Den".into(),
            connected: automation == Automation::Automated,
            automation,
            ..Default::default()
        }
    }

    fn view(tv: TvView) -> View {
        let mut view = View {
            daemon_alive: true,
            daemon_hydrated: true,
            ..Default::default()
        };
        view.tvs.insert(DEN, tv);
        view
    }

    fn tell(state: Automation) -> Vec<News> {
        vec![News::Tell {
            tv: DEN,
            name: "Den".into(),
            state,
        }]
    }

    /// News that has seen the Den connected and automated.
    fn following() -> AutomationNews {
        let mut news = AutomationNews::default();
        assert!(news.observe(&view(tv(Automation::Automated))).is_empty());
        news
    }

    /// The redial of a dropped link, in flight.
    fn redialing() -> TvView {
        TvView {
            reconnecting: true,
            ..tv(Automation::Unreachable)
        }
    }

    #[test]
    fn a_tv_that_becomes_unresponsive_is_told_once_and_withdrawn_when_it_recovers() {
        let mut news = following();
        let unresponsive = view(tv(Automation::Unresponsive));
        assert_eq!(news.observe(&unresponsive), tell(Automation::Unresponsive));
        assert!(news.observe(&unresponsive).is_empty(), "no repeat");
        assert_eq!(
            news.observe(&view(tv(Automation::Automated))),
            [News::Withdraw(DEN)]
        );
        // A second stay is news again.
        assert_eq!(news.observe(&unresponsive), tell(Automation::Unresponsive));
    }

    #[test]
    fn an_outage_is_told_when_its_first_redial_fails() {
        let mut news = following();
        assert!(news.observe(&view(redialing())).is_empty());
        assert_eq!(
            news.observe(&view(tv(Automation::Unreachable))),
            tell(Automation::Unreachable)
        );
        // The later redials of the same outage say nothing more.
        assert!(news.observe(&view(redialing())).is_empty());
        assert!(news.observe(&view(tv(Automation::Unreachable))).is_empty());
    }

    #[test]
    fn an_outage_the_first_redial_ends_says_nothing() {
        let mut news = following();
        assert!(news.observe(&view(redialing())).is_empty());
        assert!(news.observe(&view(tv(Automation::Automated))).is_empty());
    }

    /// The automation can arrive before the link that explains it: a link
    /// still read as connected isn't one that is down and idle.
    #[test]
    fn the_automation_arriving_before_the_link_waits_for_it() {
        let mut news = following();
        let link_not_heard = TvView {
            connected: true,
            ..tv(Automation::Unreachable)
        };
        assert!(news.observe(&view(link_not_heard)).is_empty());
        assert!(news.observe(&view(redialing())).is_empty());
        assert_eq!(
            news.observe(&view(tv(Automation::Unreachable))),
            tell(Automation::Unreachable)
        );
    }

    /// And the link can arrive first: down and idle under an automation
    /// that still reads automated says nothing until the automation does.
    #[test]
    fn the_link_arriving_before_the_automation_waits_for_it() {
        let mut news = following();
        let automation_not_heard = TvView {
            connected: false,
            ..tv(Automation::Automated)
        };
        assert!(news.observe(&view(automation_not_heard)).is_empty());
        assert_eq!(
            news.observe(&view(tv(Automation::Unreachable))),
            tell(Automation::Unreachable)
        );
    }

    #[test]
    fn a_tv_waiting_for_the_pcs_network_or_adapter_isnt_told() {
        for wait in [LinkWait::Network, LinkWait::Device] {
            let mut news = following();
            let waiting = TvView {
                waiting_for: Some(wait),
                ..tv(Automation::Unreachable)
            };
            assert!(news.observe(&view(waiting)).is_empty());
            // The network is back and the dial after it fails: that is.
            assert!(news.observe(&view(redialing())).is_empty());
            assert_eq!(
                news.observe(&view(tv(Automation::Unreachable))),
                tell(Automation::Unreachable)
            );
        }
    }

    #[test]
    fn the_state_at_first_sight_isnt_told() {
        let mut news = AutomationNews::default();
        assert!(news.observe(&view(tv(Automation::Unresponsive))).is_empty());
        assert!(news.observe(&view(tv(Automation::Unresponsive))).is_empty());
        // Nor is anything while the daemon's state is still arriving.
        let mut news = following();
        let mut hydrating = view(tv(Automation::Unresponsive));
        hydrating.daemon_hydrated = false;
        assert!(news.observe(&hydrating).is_empty());
        assert!(news.observe(&view(tv(Automation::Unresponsive))).is_empty());
    }

    /// After a daemon start a TV in standby doesn't answer its first
    /// dials: it reads automated, then unreachable, having never been
    /// connected.
    #[test]
    fn a_tv_never_seen_connected_isnt_told() {
        let mut news = AutomationNews::default();
        let dialing = TvView {
            connected: false,
            reconnecting: true,
            ..tv(Automation::Automated)
        };
        assert!(news.observe(&view(dialing)).is_empty());
        assert!(news.observe(&view(tv(Automation::Unreachable))).is_empty());
    }

    #[test]
    fn a_state_reached_while_paused_or_unmanaged_isnt_told() {
        for from in [Automation::Paused, Automation::Unmanaged] {
            let mut news = following();
            let held = TvView {
                connected: true,
                ..tv(from)
            };
            assert!(news.observe(&view(held)).is_empty());
            assert!(news.observe(&view(tv(Automation::Unreachable))).is_empty());
            // Nor later in the same stay.
            assert!(news.observe(&view(tv(Automation::Unreachable))).is_empty());
            assert!(news.observe(&view(tv(Automation::Automated))).is_empty());
        }
    }

    #[test]
    fn moving_between_the_two_states_replaces_what_was_said() {
        let mut news = following();
        assert_eq!(
            news.observe(&view(tv(Automation::Unresponsive))),
            tell(Automation::Unresponsive)
        );
        assert_eq!(
            news.observe(&view(tv(Automation::Unreachable))),
            tell(Automation::Unreachable)
        );
        assert_eq!(
            news.observe(&view(tv(Automation::Paused))),
            [News::Withdraw(DEN)]
        );
    }

    #[test]
    fn the_daemon_or_the_tv_going_takes_back_what_was_said() {
        let mut news = following();
        news.observe(&view(tv(Automation::Unresponsive)));
        let mut gone = view(tv(Automation::Unresponsive));
        gone.daemon_alive = false;
        assert_eq!(news.observe(&gone), [News::Withdraw(DEN)]);
        // Back with the TV still unresponsive: a first sight, not news.
        assert!(news.observe(&view(tv(Automation::Unresponsive))).is_empty());

        let mut news = following();
        news.observe(&view(tv(Automation::Unresponsive)));
        let mut removed = view(tv(Automation::Automated));
        removed.tvs.clear();
        assert_eq!(news.observe(&removed), [News::Withdraw(DEN)]);
    }
}
