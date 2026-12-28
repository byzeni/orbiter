//! What the fleet's state says of an account: the profile and module it flies on now, its view for
//! the UI, what the other accounts nearby see.

use super::*;

impl State {
    /// The account's notes to the hub in (see [`game::hub::Hub::exchange`]), the hub as it sees
    /// it out: its session's game server (none without one), its hero and map from its world,
    /// and running while its bot runs in the game.
    pub(super) fn exchange(
        &mut self,
        id: &str,
        notes: game::hub::Notes,
        now: game::hub::Stamp,
    ) -> game::hub::View {
        let live = self.live.get(id);
        let session = live.and_then(|l| l.session.as_ref());
        let user_id = session.and_then(|(_, s)| s.user_id.parse().ok());
        // The world only to copy its hero's name and map: not held over the exchange.
        let (name, map) = (live.and_then(|l| l.connection.as_ref())).map_or_else(
            || (String::new(), None),
            |c| {
                let world = c.events.world();
                let name = world
                    .hero
                    .as_ref()
                    .map_or_else(String::new, |h| h.name.clone());
                (name, world.map_id)
            },
        );
        let who = game::hub::Who {
            account: id,
            server: session
                .map(|(server, _)| server.as_str())
                .filter(|_| user_id.is_some()),
            user_id: user_id.unwrap_or(0),
            name: &name,
            map,
            running: live.is_some_and(|l| l.running && l.status == Status::Online),
        };
        self.hub.exchange(&who, notes, now)
    }

    /// The profile `account` flies on now, and its name: Auto Rotation's, an event's, the
    /// scheduled hour's or its own, running the module a gate's fallback puts instead.
    pub(super) fn flown(&self, account: &Account) -> (String, Arc<Profile>) {
        let live = self.live.get(&account.id);
        resolve(
            live.and_then(|l| l.rotation.as_ref()),
            live.and_then(|l| l.profile_override.as_ref()),
            live.and_then(|l| l.module_override.map(|i| i.module)),
            self.hour(account),
            &account.profile,
            &self.profiles,
        )
    }

    /// The module `account` flies now, as [`Self::flown`] without its profile.
    pub(super) fn flown_module(&self, account: &Account) -> ModuleKind {
        let live = self.live.get(&account.id);
        let rotation = live.and_then(|l| l.rotation.as_ref());
        let hour = self.hour(account);
        let event = live.and_then(|l| l.profile_override.as_ref());
        let (name, rotated) = resolve_name(rotation, event, hour, &account.profile, &self.profiles);
        let own = self
            .profiles
            .get(&name)
            .map_or_else(ModuleKind::default, |p| p.module);
        let instead = live.and_then(|l| l.module_override.map(|i| i.module));
        resolve_module(own, rotated, rotation, instead, hour)
    }

    /// Account `id`'s own profile, whatever it flies now.
    pub(super) fn own_profile(&self, id: &str) -> Option<&Profile> {
        (self.find(id).ok()).and_then(|a| self.profile(&a.profile).ok())
    }

    /// The scheduled hour `account` runs, which may run another profile, module or map.
    pub(super) fn hour(&self, account: &Account) -> Option<&Brush> {
        (self.scheduled.get(&account.id))
            .filter(|_| self.uses_schedule(account))
            .and_then(|b| b.as_ref())
            .filter(|b| b.run)
    }

    /// A gate's fallback module for `id` is let go once its gate opens or another module is
    /// configured (the hour's, the profile's, Auto Rotation's).
    pub(super) fn lapse_instead(&mut self, id: &str, wall: i64) {
        let Some(live) = self.live.get(id) else {
            return;
        };
        let Some(instead) = live.module_override else {
            return;
        };
        let Ok(account) = self.find(id) else {
            return;
        };
        let (_, configured) = resolve(
            live.rotation.as_ref(),
            live.profile_override.as_ref(),
            None,
            self.hour(account),
            &account.profile,
            &self.profiles,
        );
        let gates = self.gates.get(id).cloned().unwrap_or_default();
        if !instead.live(configured.module, &gates, wall) {
            tracing::info!(
                account = %id,
                "{} no longer instead of {}: back to {}",
                instead.module.name(),
                instead.gave_up.name(),
                configured.module.name()
            );
            self.live_mut(id).module_override = None;
        }
    }

    /// `account`'s profile follows a schedule (one that exists).
    pub(super) fn uses_schedule(&self, account: &Account) -> bool {
        (self.profiles.get(&account.profile)).is_some_and(|p| {
            p.scheduler.enabled
                && (p.scheduler.schedule.as_ref()).is_some_and(|s| self.schedules.contains_key(s))
        })
    }

    pub(super) fn named_schedules(&self) -> Vec<NamedSchedule> {
        named(&self.schedules, |name, schedule| NamedSchedule {
            name,
            schedule,
        })
    }

    /// What the scheduler is doing for `account`, while it's on.
    pub(super) fn scheduler_status(&self, account: &Account) -> Option<String> {
        let profile = (self.profiles.get(&account.profile)).filter(|p| p.scheduler.enabled)?;
        let Some(name) = &profile.scheduler.schedule else {
            return Some("no schedule selected".into());
        };
        let Some(schedule) = self.schedules.get(name) else {
            return Some(format!("schedule '{name}' unavailable"));
        };
        let live = self.live.get(&account.id);
        let now = schedule::Now {
            logged_out: (self.holds.get(&account.id))
                .is_some_and(|h| matches!(h.why, HoldWhy::Schedule)),
            running: live.is_some_and(|l| l.running),
            online: live.is_some_and(|l| l.status == Status::Online),
        };
        Some(schedule::status(
            self.scheduled.get(&account.id),
            schedule,
            schedule::this_hour(),
            profile.module,
            &now,
        ))
    }

    pub(super) fn named_rotation_plans(&self) -> Vec<NamedRotationPlan> {
        named(&self.rotation_plans, |name, plan| NamedRotationPlan {
            name,
            plan,
        })
    }

    pub(super) fn named_profiles(&self) -> Vec<NamedProfile> {
        let revision = |name: &str| self.profile_revisions.get(name).copied().unwrap_or(0);
        named(&self.profiles, |name, profile| NamedProfile {
            revision: revision(&name),
            name,
            profile: Profile::clone(&profile),
        })
    }

    pub(super) fn profile(&self, name: &str) -> Result<&Profile, ApiError> {
        (self.profiles.get(name).map(|p| &**p)).ok_or_else(|| no_profile(name))
    }

    /// Account `id`'s game connection, while it's in the game.
    pub(super) fn connection(&self, id: &str) -> Result<&Connection, ApiError> {
        (self.live.get(id))
            .and_then(|l| l.connection.as_ref())
            .ok_or_else(|| ApiError::new(NOT_IN_GAME))
    }

    /// A hold that lets the account back in (a relog, a hangar switch) dropped: disconnected
    /// by hand, it stays out.
    pub(super) fn drop_back_hold(&mut self, id: &str) {
        if self.holds.get(id).is_some_and(|h| h.back) {
            self.holds.remove(id);
        }
    }

    /// Not while the account logs out: a hand action would break the logout off.
    pub(super) fn not_logging_out(&self, id: &str) -> Result<(), ApiError> {
        if self.status_of(id) == Status::LoggingOut {
            return Err(ApiError::new("The account is logging out"));
        }
        Ok(())
    }

    /// The names known without the website, by user id: the players the accounts see, and the
    /// accounts' own heroes.
    pub(super) fn known_names(&self) -> BTreeMap<u32, String> {
        let games = || self.live.values().filter_map(|l| l.game.as_ref());
        let seen = (games().flat_map(|g| g.ships.values()))
            .filter(|s| s.kind != ShipKind::Npc && !s.name.is_empty())
            .filter_map(|s| Some((u32::try_from(s.id).ok()?, s.name.clone())));
        let heroes = (self.accounts.iter()).filter_map(|a| {
            let name = self.live.get(&a.id)?.game.as_ref()?.hero_name.clone();
            let id = u32::try_from(self.user_id(&a.id)?).ok()?;
            (!name.is_empty()).then_some((id, name))
        });
        seen.chain(heroes).collect()
    }

    pub(super) fn find(&self, id: &str) -> Result<&Account, ApiError> {
        self.accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(no_such)
    }

    pub(super) fn status_of(&self, id: &str) -> Status {
        self.live.get(id).map_or(Status::Offline, |l| l.status)
    }

    /// Whether `connection` is still the account's game connection.
    pub(super) fn is_current(&self, id: &str, connection: u64) -> bool {
        self.live
            .get(id)
            .and_then(|l| l.connection.as_ref())
            .is_some_and(|c| c.number == connection)
    }

    pub(super) fn live_mut(&mut self, id: &str) -> &mut Live {
        if !self.live.contains_key(id) {
            let fresh = self.fresh_live(id);
            self.live.insert(id.to_owned(), fresh);
        }
        self.live.get_mut(id).expect("inserted above")
    }

    /// Every account's session stats, as saved.
    pub(super) fn stats_file(&self) -> StatsFile {
        let accounts = (self.stats.iter())
            .map(|(id, stats)| (id.clone(), stats.lock().unwrap().clone()))
            .collect();
        StatsFile { accounts }
    }

    /// A new live state for `id`, going on with its session stats.
    pub(super) fn fresh_live(&mut self, id: &str) -> Live {
        let stats = self.stats.entry(id.to_owned()).or_default();
        Live {
            stats: Arc::clone(stats),
            ..Live::default()
        }
    }

    /// The NPCs the other accounts online on `id`'s server and map see, and those accounts, for
    /// its view.
    pub(super) fn fleet(
        &self,
        id: &str,
        game: &GameView,
    ) -> (BTreeMap<i32, FleetNpc>, Vec<FleetShip>) {
        let server = |id: &str| (self.live.get(id)?.session.as_ref()).map(|(s, _)| s.as_str());
        let Some(mine) = server(id) else {
            return Default::default();
        };
        let others = (self.accounts.iter())
            .filter(|a| a.id != id && self.status_of(&a.id) == Status::Online)
            .filter(|a| server(&a.id) == Some(mine))
            .filter_map(|a| Some((a.name.as_str(), self.live.get(&a.id)?.game.as_ref()?)));
        let others: Vec<_> = others.collect();
        (
            fleet_npcs(game, others.iter().copied()),
            fleet_ships(game, others.iter().map(|(_, g)| *g)),
        )
    }

    pub(super) fn update(&self, account: &Account) -> AccountUpdate {
        let live = self.live.get(&account.id);
        let game = live.and_then(|l| l.game.clone()).map(|mut game| {
            (game.fleet_npcs, game.fleet_ships) = self.fleet(&account.id, &game);
            game
        });
        let details = (live.filter(|l| l.game.is_some())).and_then(|l| l.details.clone());
        let stats = (self.stats.get(&account.id)).map(|s| s.lock().unwrap().view());
        let view = AccountView {
            id: account.id.clone(),
            name: account.name.clone(),
            server: account.server,
            login: match &account.login {
                Login::Password { username, .. } => LoginView::Password {
                    username: username.clone(),
                },
                Login::Sid { .. } => LoginView::Sid {},
            },
            options: account.options,
            proxy: (account.proxy.as_ref()).map(|p| p.view(!account.proxy_off)),
            profile: account.profile.clone(),
            status: match live.map_or(Status::Offline, |l| l.status) {
                Status::Offline => AccountStatus::Offline,
                Status::Connecting => AccountStatus::Connecting,
                Status::Online if live.is_some_and(|l| l.running) => AccountStatus::Running,
                Status::Online => AccountStatus::Online,
                Status::LoggingOut => AccountStatus::LoggingOut,
            },
            problem: live.and_then(|l| l.problem.clone()),
            session: live
                .and_then(|l| l.session.as_ref())
                .map(|(server, s)| SessionView {
                    server: server.clone(),
                    user_id: s.user_id.clone(),
                    map_id: s.map_id,
                    hangars: (s.hangars.iter())
                        .map(|h| HangarView {
                            id: i32::try_from(h.id).unwrap_or(0),
                            slot: h.slot,
                            ship: h.ship.clone(),
                            name: h.name.clone(),
                            active: h.active,
                        })
                        .collect(),
                })
                .map(Box::new),
            game: game.as_ref().map(GameSummary::from),
            running: live.is_some_and(|l| l.running),
            scheduler: self.scheduler_status(account),
            rotation: Box::new(account.rotation.clone()),
            rotation_status: live.and_then(|l| l.rotation_status.clone()).map(Box::new),
            command: self.commands.get(&account.id).copied(),
            gates: Box::new(self.gates.get(&account.id).cloned().unwrap_or_default()),
            stats: stats.as_ref().map(StatsSummary::from),
            watching: self.windows.contains_key(&account.id),
            group: account.group.clone(),
            module: self.flown_module(account),
            pact: account.pact.clone(),
        };
        AccountUpdate {
            view,
            game,
            details,
            stats,
        }
    }
}

/// Whether everyone on `map` shares it: not a gate, where every player has their own copy.
pub(super) fn shared_map(map: u32) -> bool {
    let name = game::world::map_name(map);
    let mut name = name.bytes();
    name.next().is_some_and(|c| c.is_ascii_digit()) && name.next() == Some(b'-')
}

/// The `others` on `mine`'s map that it doesn't see itself, on shared maps only.
pub(super) fn fleet_ships<'a>(
    mine: &GameView,
    others: impl Iterator<Item = &'a GameView>,
) -> Vec<FleetShip> {
    if !shared_map(mine.map_id) {
        return Vec::new();
    }
    let seen = |name: &str| mine.ships.values().any(|s| s.name == name);
    (others.filter(|g| g.map_id == mine.map_id && !seen(&g.hero_name)))
        .map(|g| FleetShip {
            name: g.hero_name.clone(),
            x: g.x,
            y: g.y,
            target: g.target.clone(),
            arrives_in: g.arrives_in,
        })
        .collect()
}

/// The NPCs the `others` (by account name) see on `mine`'s map that it doesn't, each once: on
/// shared maps only, as every player has their own copy of a gate.
pub(super) fn fleet_npcs<'a>(
    mine: &GameView,
    others: impl Iterator<Item = (&'a str, &'a GameView)>,
) -> BTreeMap<i32, FleetNpc> {
    if !shared_map(mine.map_id) {
        return BTreeMap::new();
    }
    let mut npcs = BTreeMap::new();
    for (by, other) in others.filter(|(_, g)| g.map_id == mine.map_id) {
        for ship in other.ships.values() {
            if ship.kind == ShipKind::Npc
                && !mine.ships.contains_key(&ship.id)
                && !npcs.contains_key(&ship.id)
            {
                let npc = FleetNpc {
                    id: ship.id,
                    name: ship.name.clone(),
                    x: ship.x,
                    y: ship.y,
                    target: ship.target.clone(),
                    arrives_in: ship.arrives_in,
                    by: by.to_owned(),
                };
                npcs.insert(ship.id, npc);
            }
        }
    }
    npcs
}

/// The profile a bot runs on, and its name: Auto Rotation's target first, then the profile the
/// Event Config Changer switched to, then the scheduled hour's, then the account's own. A
/// rotation's profile runs its own module and map (or the target's module); otherwise the
/// hour's module and map go over the profile's; a gate's fallback module (`instead`) over
/// those, and the rotation's module over that.
pub(super) fn resolve(
    rotation: Option<&game::behaviours::rotation::Target>,
    event: Option<&String>,
    instead: Option<ModuleKind>,
    hour: Option<&Brush>,
    own: &str,
    profiles: &BTreeMap<String, Arc<Profile>>,
) -> (String, Arc<Profile>) {
    let (name, rotated) = resolve_name(rotation, event, hour, own, profiles);
    let mut profile = profiles.get(&name).cloned().unwrap_or_default();
    let module = resolve_module(profile.module, rotated, rotation, instead, hour);
    let map = (hour.filter(|_| !rotated))
        .and_then(|h| h.working_map)
        .or(profile.working_map);
    // Shared as it is, copied only for a change: a bot asks for it every tick.
    if (module, map) != (profile.module, profile.working_map) {
        let profile = Arc::make_mut(&mut profile);
        (profile.module, profile.working_map) = (module, map);
    }
    (name, profile)
}

/// [`resolve`]'s profile name, and whether it's Auto Rotation's.
pub(super) fn resolve_name(
    rotation: Option<&game::behaviours::rotation::Target>,
    event: Option<&String>,
    hour: Option<&Brush>,
    own: &str,
    profiles: &BTreeMap<String, Arc<Profile>>,
) -> (String, bool) {
    let known = |p: &String| profiles.contains_key(p);
    let rotated = rotation.and_then(|t| t.profile.clone()).filter(known);
    let is_rotated = rotated.is_some();
    let name = rotated
        .or_else(|| event.cloned().filter(known))
        .or_else(|| hour.and_then(|b| b.profile.clone()).filter(known))
        .unwrap_or_else(|| own.to_owned());
    (name, is_rotated)
}

/// [`resolve`]'s module over the profile's `own`.
pub(super) fn resolve_module(
    own: ModuleKind,
    rotated: bool,
    rotation: Option<&game::behaviours::rotation::Target>,
    instead: Option<ModuleKind>,
    hour: Option<&Brush>,
) -> ModuleKind {
    let hour = hour.filter(|_| !rotated).and_then(|h| h.module);
    (rotation.and_then(|t| t.module))
        .or(instead)
        .or(hour)
        .unwrap_or(own)
}

#[cfg(test)]
mod tests {
    use orbiter_protocol::{Message, ShipCreateCommand, ShipInitializationCommand};

    use super::*;
    use crate::game::world::World;

    /// The view of a hero on `map` that sees the ships `(id, npc)`.
    fn seeing(map: i32, ships: &[(i32, bool)]) -> GameView {
        let mut world = World::default();
        world.apply(
            &Message::ShipInitializationCommand(ShipInitializationCommand {
                userId: 1,
                typeId: "ship".into(),
                mapId: map,
                ..Default::default()
            }),
            0,
        );
        for &(id, npc) in ships {
            world.apply(
                &Message::ShipCreateCommand(ShipCreateCommand {
                    userId: id,
                    userName: format!("s{id}"),
                    typeId: "ship".into(),
                    npc,
                    x: id * 10,
                    y: 5,
                    ..Default::default()
                }),
                0,
            );
        }
        world.view(0).unwrap()
    }

    #[test]
    fn shares_the_npcs_others_see_on_the_same_shared_map() {
        // 1-1 (map 1): b sees NPC 20 and player 21; c sees 20 again and 30; d is elsewhere.
        let mine = seeing(1, &[(10, true)]);
        let (b, c, d) = (
            seeing(1, &[(10, true), (20, true), (21, false)]),
            seeing(1, &[(20, true), (30, true)]),
            seeing(2, &[(40, true)]),
        );
        let others = [("b", &b), ("c", &c), ("d", &d)];
        let shared = fleet_npcs(&mine, others.into_iter());
        let got: Vec<_> = shared
            .values()
            .map(|n| (n.id, n.by.as_str(), n.x))
            .collect();
        assert_eq!(got, [(20, "b", 200), (30, "c", 300)]);
        assert_eq!(shared.values().next().unwrap().name, "s20");

        // A galaxy gate is everyone's own: nothing shared.
        let gate = seeing(51, &[]);
        let other = seeing(51, &[(20, true)]);
        assert!(fleet_npcs(&gate, [("b", &other)].into_iter()).is_empty());
    }

    #[test]
    fn shows_the_other_accounts_on_the_map_that_it_doesnt_see() {
        // Mine sees player s21 (account c's hero); b is out of sight, d on another map.
        let mine = seeing(1, &[(21, false)]);
        let named = |mut g: GameView, name: &str| {
            g.hero_name = name.into();
            g
        };
        let (b, c, d) = (
            named(seeing(1, &[]), "b"),
            named(seeing(1, &[]), "s21"),
            named(seeing(2, &[]), "d"),
        );
        let ships = fleet_ships(&mine, [&b, &c, &d].into_iter());
        let names: Vec<_> = ships.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["b"]);
        assert!(fleet_ships(&seeing(51, &[]), [&b].into_iter()).is_empty());
    }
}
