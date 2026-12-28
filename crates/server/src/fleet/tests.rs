//! The fleet as the UI sees it: accounts signing in, playing, reconnecting and being changed.

use std::future::Future;
use std::pin::Pin;

use orbiter_protocol::frame::{FrameDecoder, FrameEncoder};
use orbiter_protocol::{
    LoginResponse, LoginResponseStatus, Message, PROTOCOL_HASH, VersionCommand,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::loadouts::loadout_name;
use super::schedules::plan_name;
use super::sign_in::{SignInArgs, SignedIn};
use super::*;
use crate::api::{BulkAction, GateSource, MapAction, ProxyKind};
use crate::login::LoginError;
use crate::store::TestDir;

/// A game server on a free port that always lets the account in, for one test connection.
async fn game_server() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut decoder = FrameDecoder::default();
        let mut encoder = FrameEncoder::following();
        let mut zero = [1];
        if socket.read_exact(&mut zero).await.is_err() {
            return;
        }
        loop {
            let message = loop {
                if let Some(message) = decoder.next_message().ok().flatten() {
                    break message;
                }
                if socket.read_buf(decoder.buf_mut()).await.unwrap_or(0) == 0 {
                    return;
                }
            };
            let replies: Vec<Message> = match message {
                Message::VersionRequest(_) => vec![Message::VersionCommand(VersionCommand {
                    version: PROTOCOL_HASH.into(),
                    equal: true,
                })],
                Message::LoginRequest(_) => vec![
                    Message::LoginResponse(LoginResponse {
                        status: LoginResponseStatus::Success,
                    }),
                    Message::ShipInitializationCommand(Default::default()),
                ],
                // The logout button: done at once, in the legacy protocol, as the server says.
                Message::UIButtonTriggerRequest(r) if r.itemId == "logout" => {
                    vec![Message::LegacyModule(orbiter_protocol::LegacyModule {
                        message: "0|l".into(),
                    })]
                }
                _ => Vec::new(),
            };
            for reply in replies {
                let frame = encoder.frame(&reply);
                if socket.write_all(&frame).await.is_err() {
                    return;
                }
            }
        }
    });
    port
}

/// Signs in without a network: password "wrong" is rejected, "offline" can't reach the
/// website, anything else works; a saved
/// session "old" has expired.
fn fake(args: SignInArgs) -> Pin<Box<dyn Future<Output = SignedIn> + Send>> {
    let SignInArgs {
        login, saved, map, ..
    } = args;
    Box::pin(async move {
        let session = GameSession {
            instance_id: 0,
            mini_client: true,
            user_id: "42".into(),
            session_id: "s".into(),
            map_id: map.unwrap_or(1),
            map_server: format!("127.0.0.1:{}", game_server().await),
            hangars: Vec::new(),
        };
        // Map 13's server can't be reached.
        if map == Some(13) {
            return Err(LoginError::Network("connection refused".into()));
        }
        if let Some(dosid) = saved.filter(|d| d.dosid != "old") {
            return Ok((dosid, session));
        }
        match login {
            Login::Password { password, .. } if password == "offline" => {
                Err(LoginError::Network("dns error".into()))
            }
            Login::Password { password, .. } if password == "wrong" => Err(LoginError::Rejected {
                code: Some("1".into()),
            }),
            Login::Password { .. } => Ok((
                Dosid {
                    server: "de2".into(),
                    dosid: "fresh".into(),
                    unity: true,
                    proxy: None,
                },
                session,
            )),
            Login::Sid { .. } => Err(LoginError::Expired),
        }
    })
}

async fn fleet_at(dir: &std::path::Path) -> Arc<Fleet> {
    // A connection task still holds the old fleet for a moment after it is aborted, and with
    // it the data directory's lock.
    until_some("the data directory to unlock", || {
        let data = DataDir::open(dir).ok()?;
        Fleet::open_with(data, fake, None, false).ok().map(Arc::new)
    })
    .await
}

/// `ready`'s answer once it has one, asked every 5 ms for up to 10 s; panics waiting for
/// `what` after that.
async fn until_some<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..2000 {
        if let Some(answer) = ready() {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("waited 10 s for {what}");
}

/// Waits as [`until_some`] for `done`.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    until_some(what, || done().then_some(())).await;
}

fn password(password: Option<&str>, options: AccountOptions) -> AccountInput {
    AccountInput {
        name: "Main".into(),
        server: None,
        login: LoginInput::Password {
            username: "pilot".into(),
            password: password.map(Into::into),
        },
        options,
        proxy: None,
        profile: DEFAULT_PROFILE.into(),
        group: None,
    }
}

fn create(fleet: &Arc<Fleet>, account: AccountInput) -> String {
    match fleet.call(Call::CreateAccount { account }).unwrap() {
        Reply::CreateAccount { id } => id,
        _ => unreachable!(),
    }
}

fn view(fleet: &Fleet, id: &str) -> AccountView {
    full(fleet, id).view
}

/// The account as a UI watching it sees it.
fn full(fleet: &Fleet, id: &str) -> AccountUpdate {
    let state = fleet.state.lock().unwrap();
    state.update(state.find(id).unwrap())
}

/// The account once it's done connecting or logging out.
async fn settled(fleet: &Fleet, id: &str) -> AccountView {
    // A logout waits for 3 s of quiet first.
    until_some("the account to settle", || {
        let account = view(fleet, id);
        let busy = matches!(
            account.status,
            AccountStatus::Connecting | AccountStatus::LoggingOut
        );
        (!busy).then_some(account)
    })
    .await
}

fn with_proxy(name: &str, user: &str, pass: &str, proxy_pass: &str) -> AccountInput {
    let mut account = password(Some(pass), AccountOptions::default());
    account.name = name.into();
    account.login = LoginInput::Password {
        username: user.into(),
        password: Some(pass.into()),
    };
    account.proxy = Some(ProxyInput {
        kind: ProxyKind::Socks5,
        host: "10.0.0.1".into(),
        port: 1080,
        username: "pu".into(),
        password: Some(proxy_pass.into()),
        enabled: true,
    });
    account
}

fn saved(fleet: &Fleet, name: &str) -> Account {
    let state = fleet.state.lock().unwrap();
    (state.accounts.iter().find(|a| a.name == name).cloned()).unwrap()
}

fn group_named(fleet: &Arc<Fleet>, name: &str) -> String {
    match fleet
        .call(Call::CreateAccountGroup {
            name: name.into(),
            colour: "#3fb97a".into(),
        })
        .unwrap()
    {
        Reply::CreateAccountGroup { id } => id,
        _ => unreachable!(),
    }
}

fn put_in(fleet: &Arc<Fleet>, ids: &[String], group: &str) {
    let call = Call::SetAccountGroup {
        ids: ids.to_vec(),
        group: Some(group.into()),
    };
    fleet.call(call).unwrap();
}

async fn backup_of(fleet: &Arc<Fleet>) -> String {
    match fleet.export_accounts("long enough".into()).await.unwrap() {
        Reply::ExportAccounts { file, .. } => file,
        _ => unreachable!(),
    }
}

async fn restore(fleet: &Arc<Fleet>, file: &str, groups: &[&str]) -> (u32, u32, Vec<String>) {
    let groups: Vec<_> = groups.iter().map(|&g| g.to_owned()).collect();
    let reply = fleet.import_accounts(file.into(), "long enough".into(), &groups);
    match reply.await.unwrap() {
        Reply::ImportAccounts {
            added,
            updated,
            skipped,
        } => (added, updated, skipped),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn a_backup_restores_its_accounts_with_proxies_and_groups_on_another_fleet() {
    let (from_dir, to_dir) = (TestDir::new(), TestDir::new());
    let from = fleet_at(&from_dir).await;
    let main = create(&from, with_proxy("Main", "pilot", "pw1", "ppw"));
    create(&from, with_proxy("Alt", "alt", "pw2", "ppw2"));
    let mut sid = password(None, AccountOptions::default());
    sid.name = "Sid".into();
    sid.server = Some(Server::Int1);
    sid.login = LoginInput::Sid {
        sid: Some("abc".into()),
    };
    create(&from, sid);
    let farm = group_named(&from, "Farm");
    put_in(&from, std::slice::from_ref(&main), &farm);
    let short = from.export_accounts("short".into()).await;
    assert_eq!(short.err().unwrap().message, "Use at least 10 characters");
    let Reply::ExportAccounts { file, accounts } =
        from.export_accounts("long enough".into()).await.unwrap()
    else {
        unreachable!()
    };
    // Password logins only, sealed: no secret readable in the file.
    assert_eq!(accounts, 2);
    assert!(!file.contains("pw1") && !file.contains("pilot") && !file.contains("ppw"));
    assert!(!file.contains("Farm"));

    let to = fleet_at(&to_dir).await;
    let wrong = to.read_backup(file.clone(), "not the one".into()).await;
    assert_eq!(wrong.err().unwrap().message, "Wrong password.");
    let Reply::ReadBackup { groups } = (to.read_backup(file.clone(), "long enough".into()))
        .await
        .unwrap()
    else {
        unreachable!()
    };
    let listed: Vec<_> = (groups.iter())
        .map(|g| (g.key.as_str(), g.name.as_str(), g.accounts.join(",")))
        .collect();
    assert_eq!(
        listed,
        [
            ("Farm", "Farm", "Main".to_owned()),
            ("", "Ungrouped", "Alt".to_owned())
        ]
    );
    assert_eq!(groups[0].colour.as_deref(), Some("#3fb97a"));

    // Only the Farm group: Main, its proxy, and a Farm group made for it.
    assert_eq!(restore(&to, &file, &["Farm"]).await, (1, 0, vec![]));
    let restored = saved(&to, "Main");
    assert!(matches!(
        restored.login,
        Login::Password { ref username, ref password } if username == "pilot" && password == "pw1"
    ));
    assert_eq!(restored.proxy.as_ref().unwrap().password, "ppw");
    assert!(restored.session.is_none());
    assert_ne!(restored.id, main);
    let state = to.state.lock().unwrap();
    assert_eq!(state.accounts.len(), 1);
    let group = &state.groups[0];
    assert_eq!(
        (group.name.as_str(), group.colour.as_str()),
        ("Farm", "#3fb97a")
    );
    assert_eq!(restored.group.as_ref(), Some(&group.id));
    drop(state);
}

/// Names needn't be unique: two accounts of one name restore as two, not one over the other.
#[tokio::test]
async fn accounts_of_the_same_name_restore_as_each() {
    let (from_dir, to_dir) = (TestDir::new(), TestDir::new());
    let from = fleet_at(&from_dir).await;
    create(&from, with_proxy("Main", "one", "pw1", "p"));
    create(&from, with_proxy("Main", "two", "pw2", "p"));
    let file = backup_of(&from).await;
    assert_eq!(restore(&from, &file, &[""]).await, (0, 2, vec![]));
    let to = fleet_at(&to_dir).await;
    assert_eq!(restore(&to, &file, &[""]).await, (2, 0, vec![]));
    for fleet in [&from, &to] {
        let state = fleet.state.lock().unwrap();
        let mut users: Vec<_> = (state.accounts.iter())
            .map(|a| match &a.login {
                Login::Password { username, .. } => username.as_str(),
                Login::Sid { .. } => "",
            })
            .collect();
        users.sort_unstable();
        assert_eq!(users, ["one", "two"]);
    }
}

#[tokio::test]
async fn restoring_updates_in_place_keeps_the_rest_and_skips_accounts_in_use() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let main = create(&fleet, with_proxy("Main", "pilot", "old", "local"));
    let busy = create(&fleet, with_proxy("Busy", "busy", "pw", "x"));
    let farm = group_named(&fleet, "Farm");
    put_in(&fleet, &[main.clone(), busy.clone()], &farm);
    {
        let mut state = fleet.state.lock().unwrap();
        let account = state.accounts.iter_mut().find(|a| a.id == main).unwrap();
        account.session = Some(SavedSession {
            server: "int1".into(),
            dosid: "d".into(),
        });
    }
    let file = backup_of(&fleet).await;
    // Changed here after the backup: another proxy host and group, one more account.
    let mut changed = with_proxy("Main", "pilot", "old", "changed");
    changed.proxy.as_mut().unwrap().host = "10.9.9.9".into();
    fleet
        .call(Call::UpdateAccount {
            id: main.clone(),
            account: changed,
        })
        .unwrap();
    let other = create(&fleet, with_proxy("Other", "other", "pw", "x"));
    fleet.state.lock().unwrap().live_mut(&busy).status = Status::Online;

    assert_eq!(
        restore(&fleet, &file, &["Farm"]).await,
        (0, 1, vec!["Busy".to_owned()])
    );
    let kept = saved(&fleet, "Main");
    assert_eq!(kept.id, main);
    assert_eq!(kept.group.as_ref(), Some(&farm));
    // The file's proxy, the same login's session.
    assert_eq!(kept.proxy.as_ref().unwrap().host, "10.0.0.1");
    assert_eq!(kept.proxy.as_ref().unwrap().password, "local");
    assert!(kept.session.is_some());
    let state = fleet.state.lock().unwrap();
    assert!(state.find(&other).is_ok() && state.find(&busy).is_ok());
    // No second Farm group.
    assert_eq!(state.groups.len(), 1);
}

#[tokio::test]
async fn the_proxy_keeps_its_password_and_never_shows_it() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let input = |user: &str, pass: Option<&str>| {
        let mut account = password(Some("pw"), AccountOptions::default());
        account.proxy = Some(ProxyInput {
            kind: ProxyKind::Socks5,
            host: " 10.0.0.1 ".into(),
            port: 1080,
            username: user.into(),
            password: pass.map(Into::into),
            enabled: true,
        });
        account
    };
    let id = create(&fleet, input("u", Some("secret")));
    let saved = |fleet: &Fleet| {
        let state = fleet.state.lock().unwrap();
        state.find(&id).unwrap().proxy.clone().unwrap()
    };
    assert_eq!(saved(&fleet).host, "10.0.0.1");
    let shown = serde_json::to_string(&view(&fleet, &id)).unwrap();
    assert!(shown.contains("\"hasPassword\":true") && !shown.contains("secret"));

    let update = |account| Call::UpdateAccount {
        id: id.clone(),
        account,
    };
    fleet.call(update(input("u", None))).unwrap();
    assert_eq!(saved(&fleet).password, "secret");
    // Another username doesn't get the old one's password.
    fleet.call(update(input("v", None))).unwrap();
    assert_eq!(saved(&fleet).password, "");
    let mut off = input("v", None);
    off.proxy = None;
    fleet.call(update(off)).unwrap();
    assert!(view(&fleet, &id).proxy.is_none());

    let mut bad = input("", Some("secret"));
    bad.proxy.as_mut().unwrap().username = String::new();
    let err = fleet.call(Call::CreateAccount { account: bad }).err();
    assert_eq!(
        err,
        Some(ApiError::new(
            "Enter the proxy's username with its password"
        ))
    );
    drop(fleet);
}

#[tokio::test]
async fn side_logs_go_to_their_own_files_by_account_and_kind() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    fleet.log_side("Pilot One", "game", "Received 1,000 credits");
    fleet.log_side("Pilot One", "deaths", "killed");
    let read = |name| std::fs::read_to_string(dir.join("logs").join(name)).unwrap();
    assert!(read("Pilot_One.game.log").ends_with("UTC] Received 1,000 credits\n"));
    assert!(read("Pilot_One.deaths.log").ends_with("UTC] killed\n"));
}

#[tokio::test]
async fn create_needs_a_password_and_update_keeps_it() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let account = password(None, AccountOptions::default());
    let err = fleet.call(Call::CreateAccount { account }).err();
    assert_eq!(err, Some(ApiError::new("Enter the password")));

    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let account = password(None, AccountOptions::default());
    fleet
        .call(Call::UpdateAccount {
            id: id.clone(),
            account,
        })
        .unwrap();
    let saved = fleet.state.lock().unwrap().find(&id).unwrap().login.clone();
    assert!(matches!(saved, Login::Password { password, .. } if password == "pw"));
}

#[tokio::test]
async fn a_session_id_needs_a_server() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let mut account = AccountInput {
        name: "Alt".into(),
        server: None,
        login: LoginInput::Sid {
            sid: Some("abc".into()),
        },
        options: AccountOptions::default(),
        proxy: None,
        profile: DEFAULT_PROFILE.into(),
        group: None,
    };
    assert!(
        fleet
            .call(Call::CreateAccount {
                account: account.clone()
            })
            .is_err()
    );
    account.server = Some(Server::De2);
    fleet.call(Call::CreateAccount { account }).unwrap();
}

/// The hub follows the fleet's own data: an account is ours on its session's game server
/// from the sign-in on, its bot's notes go there, and its posts leave once its bot stops.
#[tokio::test]
async fn the_hub_follows_the_accounts_session_and_bot() {
    use game::behaviours::shared_danger::Killed;
    use game::hub::{Notes, Post, View, Who};
    #[derive(Clone, PartialEq)]
    struct Marker;
    impl Post for Marker {}
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    let (server, user_id) = {
        let state = fleet.state.lock().unwrap();
        let (server, session) = state.live[&id].session.clone().unwrap();
        (server, session.user_id.parse::<i32>().unwrap())
    };
    let exchange = |account: &str, user_id, notes| -> View {
        let mut state = fleet.state.lock().unwrap();
        let who = Who {
            account,
            server: Some(&server),
            user_id,
            name: account,
            map: None,
            running: true,
        };
        state.hub.exchange(&who, notes, fleet.stamp())
    };
    let probe = || exchange("probe", -1, Notes::default());
    // Ours there from the sign-in, its bot never run.
    assert!(probe().foe(Some(user_id), "anyone").is_none());
    // Stopped in the game, its bot's news still goes to its session's game server.
    let mut notes = Notes::default();
    let foe = probe().foe(None, "Pusher").unwrap();
    notes.tell(Killed { foe, died: 1 });
    assert!(fleet.bot_game(&id, notes).is_none());
    let told: Vec<_> = (probe().on_server().events::<Killed>())
        .map(|e| e.by.account.to_string())
        .collect();
    assert_eq!(told, [id.as_str()]);
    // Running, its posts stay while its bot runs, though an old bot's task ends.
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    let mut notes = Notes::default();
    notes.post(Marker);
    exchange(&id, user_id, notes);
    let marked = || probe().on_server().posts::<Marker>().count() == 1;
    assert!(marked());
    fleet.bot_ended(&id, Some(tokio::spawn(async {}).id()));
    assert!(marked());
    // Stopped: its bot's task ends, and its posts go with it.
    fleet.call(Call::StopAccount { id: id.clone() }).unwrap();
    until("the posts off the hub", || !marked()).await;
    drop(fleet);
}

#[tokio::test]
async fn map_actions_in_the_game_and_a_stopped_bot_ticks_for_a_jump_or_a_flight() {
    use MapAction;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let act = |action| {
        fleet.call(Call::MapAction {
            id: id.clone(),
            action,
        })
    };
    let refused = |action| act(action).err().map(|e| e.message);
    assert_eq!(
        refused(MapAction::StopAttack).as_deref(),
        Some("The account isn't in the game")
    );

    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    until("the hero", || view(&fleet, &id).game.is_some()).await;
    assert!(act(MapAction::StopAttack).is_ok());
    assert_eq!(
        refused(MapAction::Repair).as_deref(),
        Some("No repair bot on the item bar")
    );
    // Not in the first 15 s ("Jump blocked").
    assert_eq!(
        refused(MapAction::Jump { portal: 1 }).as_deref(),
        Some("Jump blocked just after the login")
    );

    // Stopped, the bot plays only while a jump is asked for by hand, and not running.
    let events = {
        let state = fleet.state.lock().unwrap();
        Arc::clone(&state.live[&id].connection.as_ref().unwrap().events)
    };
    assert!(fleet.bot_game(&id, Default::default()).is_none());
    events.world().by_hand = Some(game::manual::ByHand::Jump(1));
    assert!(
        fleet
            .bot_game(&id, Default::default())
            .is_some_and(|g| !g.running)
    );
    // Its tick drops a jump through a gate that isn't there.
    {
        let state = fleet.state.lock().unwrap();
        let live = state.live.get(&id).unwrap();
        assert!(live.bot.is_none() && !live.running);
    }
    fleet.spawn_bot(fleet.state.lock().unwrap().live_mut(&id), &id);
    until("the flight by hand to end", || {
        events.world().by_hand.is_none()
    })
    .await;
    assert_eq!(events.world().by_hand, None);
    assert!(fleet.bot_game(&id, Default::default()).is_none());
    assert_eq!(view(&fleet, &id).status, AccountStatus::Online);
    // A click on the map drops a jump asked for and not yet made.
    events.world().by_hand = Some(game::manual::ByHand::Jump(1));
    let clicked = fleet.call(Call::MoveHero {
        id: id.clone(),
        x: 100,
        y: 100,
    });
    assert!(clicked.is_ok());
    assert_eq!(
        events.world().by_hand,
        Some(game::manual::ByHand::Move((100, 100)))
    );
    // The stopped bot ticks for the flight alone, and idles once the ship is there.
    assert!(
        fleet
            .bot_game(&id, Default::default())
            .is_some_and(|g| !g.running)
    );
    until("the flight by hand to end", || {
        events.world().by_hand.is_none()
    })
    .await;
    assert_eq!(events.world().by_hand, None);
    assert!(fleet.bot_game(&id, Default::default()).is_none());
    let at = full(&fleet, &id).game.map(|g| (g.x, g.y));
    assert_eq!(at, Some((100, 100)));
    drop(fleet);
}

#[tokio::test]
async fn a_dropped_fleet_is_freed_while_an_account_is_in_the_game() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    let weak = Arc::downgrade(&fleet);
    drop(fleet);
    until("the fleet to be freed", || weak.upgrade().is_none()).await;
}

#[tokio::test]
async fn connect_start_stop_disconnect() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let call = |call| fleet.call(call).unwrap();

    call(Call::ConnectAccount { id: id.clone() });
    let account = settled(&fleet, &id).await;
    assert_eq!(
        account.status,
        AccountStatus::Online,
        "{:?}",
        account.problem
    );
    assert_eq!(account.session.unwrap().server, "de2");
    // The ship from the join is the hero the UI shows.
    until("a hero after the join", || view(&fleet, &id).game.is_some()).await;

    call(Call::StartAccount { id: id.clone() });
    assert_eq!(view(&fleet, &id).status, AccountStatus::Running);
    // The bot flies off within a tick or two (the fake ship has no speed, so it's there at
    // once, which shows as a new position); flying by hand meanwhile goes.
    let flown = || full(&fleet, &id).game.is_some_and(|g| (g.x, g.y) != (0, 0));
    until("the bot to move the hero", flown).await;
    let by_hand = fleet.call(Call::MoveHero {
        id: id.clone(),
        x: 1,
        y: 2,
    });
    assert!(by_hand.is_ok());
    assert!(fleet.call(Call::DeleteAccount { id: id.clone() }).is_err());
    assert!(view(&fleet, &id).running);

    // A crash report from a task that isn't the account's bot (an old one) changes nothing;
    // one from its bot stops it, saying so.
    let other = tokio::spawn(async {}).id();
    fleet.bot_crashed(&id, other);
    assert_eq!(view(&fleet, &id).status, AccountStatus::Running);
    let bot = (fleet.state.lock().unwrap().live[&id].bot.as_ref()).and_then(|b| b.id());
    fleet.bot_crashed(&id, bot.unwrap());
    let account = view(&fleet, &id);
    assert_eq!(
        (account.status, account.running),
        (AccountStatus::Online, false)
    );
    assert!(account.problem.is_some());
    call(Call::StartAccount { id: id.clone() });
    assert_eq!(view(&fleet, &id).status, AccountStatus::Running);
    call(Call::StopAccount { id: id.clone() });
    assert_eq!(view(&fleet, &id).status, AccountStatus::Online);
    // Disconnecting logs out as the client does, then the account is offline, no problem.
    call(Call::DisconnectAccount { id: id.clone() });
    assert_eq!(view(&fleet, &id).status, AccountStatus::LoggingOut);
    assert!(
        fleet
            .call(Call::MoveHero {
                id: id.clone(),
                x: 1,
                y: 2
            })
            .is_err()
    );
    let account = settled(&fleet, &id).await;
    assert_eq!(
        (account.status, account.problem),
        (AccountStatus::Offline, None)
    );
    // The session's stats stay after the logout and over the next connect (a hangar switch
    // logs out and in again), until reset.
    let runtime = |fleet: &Fleet| (fleet.state.lock().unwrap().stats[&id].lock().unwrap()).runtime;
    let ran = runtime(&fleet);
    assert!(ran > 0, "no runtime from the bot's ticks");
    call(Call::ConnectAccount { id: id.clone() });
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    assert!(runtime(&fleet) >= ran, "the stats went with the logout");
    call(Call::ResetStats { id: id.clone() });
    let reset = game::stats::Stats::default().view();
    assert_eq!(full(&fleet, &id).stats, Some(reset));

    // Asked again while logging out, it closes at once.
    call(Call::DisconnectAccount { id: id.clone() });
    call(Call::DisconnectAccount { id: id.clone() });
    assert_eq!(view(&fleet, &id).status, AccountStatus::Offline);

    // Start from offline connects first.
    call(Call::StartAccount { id: id.clone() });
    let account = settled(&fleet, &id).await;
    assert_eq!(
        account.status,
        AccountStatus::Running,
        "{:?}",
        account.problem
    );
    // The first connection ending late doesn't touch the second.
    fleet.game_ended(&id, 0, Problem::Closed);
    assert_eq!(view(&fleet, &id).status, AccountStatus::Running);
    call(Call::DisconnectAccount { id: id.clone() });
    settled(&fleet, &id).await;
    call(Call::DeleteAccount { id });
}

#[tokio::test]
async fn profiles_are_shared_renamed_and_kept() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let call = |call| fleet.call(call);
    let names = |fleet: &Fleet| -> Vec<String> {
        fleet
            .state
            .lock()
            .unwrap()
            .profiles
            .keys()
            .cloned()
            .collect()
    };
    // There is a default one from the start, and every account begins with it.
    assert_eq!(names(&fleet), [DEFAULT_PROFILE]);
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    assert_eq!(view(&fleet, &id).profile, DEFAULT_PROFILE);

    // A copy keeps the settings; a name is trimmed and taken once.
    let mut wide = Profile::default();
    wide.roaming.sequential = true;
    call(Call::UpdateProfile {
        name: DEFAULT_PROFILE.into(),
        profile: Box::new(wide.clone()),
        revision: None,
    })
    .unwrap();
    call(Call::CreateProfile {
        name: " farm ".into(),
        from: Some(DEFAULT_PROFILE.into()),
    })
    .unwrap();
    assert!(
        call(Call::CreateProfile {
            name: "farm".into(),
            from: None
        })
        .is_err()
    );
    assert!(
        call(Call::CreateProfile {
            name: "  ".into(),
            from: None
        })
        .is_err()
    );
    assert_eq!(
        fleet.state.lock().unwrap().profiles["farm"],
        wide.clone().into()
    );

    // The account follows its profile's new name; a profile in use, or the last, stays.
    call(Call::RenameProfile {
        name: DEFAULT_PROFILE.into(),
        to: "main".into(),
    })
    .unwrap();
    assert_eq!(view(&fleet, &id).profile, "main");
    assert!(
        call(Call::DeleteProfile {
            name: "main".into()
        })
        .is_err()
    );
    call(Call::DeleteProfile {
        name: "farm".into(),
    })
    .unwrap();
    assert!(
        call(Call::DeleteProfile {
            name: "main".into()
        })
        .is_err()
    );
    // An account can't name a profile that isn't there, and is given one that is.
    assert!(
        call(Call::SetAccountProfile {
            id: id.clone(),
            profile: "nowhere".into()
        })
        .is_err()
    );
    call(Call::SetAccountProfile {
        id: id.clone(),
        profile: "main".into(),
    })
    .unwrap();
    let mut input = password(None, AccountOptions::default());
    input.profile = "nowhere".into();
    assert!(
        call(Call::UpdateAccount {
            id: id.clone(),
            account: input
        })
        .is_err()
    );

    // A box type met in the game gets a row in every profile, not collected.
    fleet.saw_box_type("PIRATE_BOOTY");
    let row = fleet.state.lock().unwrap().profiles["main"].collect.boxes["PIRATE_BOOTY"];
    assert!(!row.collect);
    // A save from a copy made before the row came doesn't drop it.
    call(Call::UpdateProfile {
        name: "main".into(),
        profile: Box::new(wide.clone()),
        revision: None,
    })
    .unwrap();
    let boxes = fleet.state.lock().unwrap().profiles["main"]
        .collect
        .boxes
        .clone();
    assert!(boxes.contains_key("PIRATE_BOOTY"));
    wide.collect.boxes.insert("PIRATE_BOOTY".into(), row);

    // All of it is still there after a restart.
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    assert_eq!(names(&fleet), ["main"]);
    assert_eq!(fleet.state.lock().unwrap().profiles["main"], wide.into());
    assert_eq!(view(&fleet, &id).profile, "main");
}

#[tokio::test]
async fn a_seen_npc_takes_the_bundled_radius_and_a_seen_box_its_wait() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    // A row's radius is the bundled table's (the bundled NPC table), and the
    // numbered variant shares its row; a box type takes its wait the same way.
    fleet.saw_npc("-=[ Devolarium ]=- 7", Some(7));
    fleet.saw_box_type("PIRATE_BOOTY");
    let state = fleet.state.lock().unwrap();
    let profile = &state.profiles[DEFAULT_PROFILE];
    let row = &profile.npc_killer.npcs["-=[ Devolarium ]=- *"];
    assert_eq!((row.radius, row.maps.clone()), (536, vec![7]));
    assert_eq!(profile.collect.boxes["PIRATE_BOOTY"].wait_ms, 5500);
    drop(state);
    // A box type the table doesn't know keeps the default (none).
    fleet.saw_box_type("BONUS_BOX");
    let state = fleet.state.lock().unwrap();
    assert_eq!(
        state.profiles[DEFAULT_PROFILE].collect.boxes["BONUS_BOX"].wait_ms,
        0
    );
}

#[tokio::test]
async fn a_lost_connection_joins_again_but_a_kick_only_while_running() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let number = |fleet: &Fleet| {
        (fleet.state.lock().unwrap().live[&id].connection.as_ref())
            .map(|c| c.number)
            .unwrap()
    };

    // Kicked while the bot runs: joined again in a while, the bot still running.
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    fleet.game_ended(&id, number(&fleet), Problem::Kicked);
    let account = view(&fleet, &id);
    assert_eq!(account.status, AccountStatus::Connecting);
    assert!(account.running && account.problem.is_some());
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();

    // Kicked while only connected: it stays offline, saying so.
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    fleet.game_ended(&id, number(&fleet), Problem::Kicked);
    let account = view(&fleet, &id);
    assert_eq!(account.status, AccountStatus::Offline);
    assert!(account.problem.is_some());

    // Paused, then kicked: offline, still saying why it paused.
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let connection = number(&fleet);
    fleet.asked(
        &id,
        connection,
        game::bot::FleetAsk::Pause("killed 5 times by Bob".into()),
    );
    fleet.game_ended(&id, connection, Problem::Kicked);
    let account = view(&fleet, &id);
    assert_eq!(account.status, AccountStatus::Offline);
    assert_eq!(
        account.problem.as_deref(),
        Some("Paused: killed 5 times by Bob, then kicked for doing nothing")
    );

    // Any other loss is joined again, running or not.
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Online);
    fleet.game_ended(&id, number(&fleet), Problem::Closed);
    assert_eq!(view(&fleet, &id).status, AccountStatus::Connecting);
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn disconnect_account_holds_it_offline_until_turned_off() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let mut profile = Profile::default();
    profile.misc.disconnect_account = true;
    let update = |profile: &Profile| {
        fleet.call(Call::UpdateProfile {
            name: DEFAULT_PROFILE.into(),
            profile: Box::new(profile.clone()),
            revision: None,
        })
    };
    update(&profile).unwrap();
    // It logs out and stays offline, saying why; connecting is refused meanwhile.
    let account = settled(&fleet, &id).await;
    assert_eq!(account.status, AccountStatus::Offline);
    assert!(account.problem.is_some());
    assert!(fleet.call(Call::ConnectAccount { id: id.clone() }).is_err());
    // Turned off: back, the bot running again.
    profile.misc.disconnect_account = false;
    update(&profile).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn the_scheduler_runs_off_hours_log_out_and_a_hand_start_lasts_the_hour() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let mut schedule = Schedule {
        brushes: vec![Brush {
            run: true,
            module: Some(ModuleKind::NpcKiller),
            ..Default::default()
        }],
        ..Schedule::default()
    };
    schedule.week[8] = Some(0);
    fleet
        .call(Call::SaveSchedule {
            name: "week".into(),
            schedule,
        })
        .unwrap();
    let mut profile = Profile::default();
    profile.scheduler.schedule = Some("week".into());
    profile.scheduler.enabled = true;
    let update = |profile: &Profile| {
        fleet
            .call(Call::UpdateProfile {
                name: DEFAULT_PROFILE.into(),
                profile: Box::new(profile.clone()),
                revision: None,
            })
            .unwrap();
    };
    update(&profile);
    let at = |hour| {
        let mut state = fleet.state.lock().unwrap();
        fleet.follow_schedules_at(&mut state, hour);
    };
    // A run hour: connected and running, on its module.
    at(8);
    let account = settled(&fleet, &id).await;
    assert_eq!(account.status, AccountStatus::Running);
    // (The status reads the real clock: only its start is certain here.)
    assert!(account.scheduler.unwrap().starts_with("Running NPC Killer"));
    assert_eq!(
        fleet
            .bot_game(&id, Default::default())
            .map(|g| g.profile.module),
        Some(ModuleKind::NpcKiller)
    );
    // A gap while in a galaxy gate: deferred until the gate is left.
    let map = |m: u32| {
        let state = fleet.state.lock().unwrap();
        let connection = state.live[&id].connection.as_ref().unwrap();
        connection.events.world().map_id = Some(m);
    };
    map(game::atlas::GG_MAPS[0]);
    at(9);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    map(1);
    // A gap: logged out and held there.
    at(9);
    let account = settled(&fleet, &id).await;
    assert_eq!(account.status, AccountStatus::Offline);
    assert!(account.scheduler.unwrap().starts_with("Logged out"));
    // Started by hand meanwhile: it stays on for the hour.
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    at(9);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    // The profile off its schedule: nothing more from it.
    profile.scheduler.enabled = false;
    update(&profile);
    at(10);
    let account = settled(&fleet, &id).await;
    assert_eq!(
        (account.status, account.scheduler),
        (AccountStatus::Running, None)
    );
    // Back on it, logged out in a gap, then the schedule deleted: let go, running again.
    profile.scheduler.enabled = true;
    update(&profile);
    at(9);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Offline);
    fleet
        .call(Call::DeleteSchedule {
            name: "week".into(),
        })
        .unwrap();
    at(9);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[test]
fn names_count_characters_not_bytes() {
    let cyrillic = "Ж".repeat(60);
    assert_eq!(plan_name(&cyrillic).unwrap(), cyrillic);
    assert_eq!(loadout_name(&cyrillic).unwrap(), cyrillic);
    assert!(plan_name(&"Ж".repeat(61)).is_err());
}

#[test]
fn the_schedules_next_hour_waits_for_a_gate_or_the_modules_hold() {
    let mut world = game::world::World::default();
    assert_eq!(switch_held(&world, true), None);
    world.holds_switch = Some("Palladium is switching to the sell ship".into());
    assert_eq!(
        switch_held(&world, true).as_deref(),
        Some("Palladium is switching to the sell ship")
    );
    // The bot stopped: its module holds nothing.
    assert_eq!(switch_held(&world, false), None);
    world.map_id = Some(game::atlas::GG_MAPS[0]);
    assert_eq!(switch_held(&world, false).as_deref(), Some("inside gate"));
}

#[test]
fn rotation_comes_before_the_event_the_hour_and_the_account() {
    use crate::api::{Brush, ModuleKind};
    use game::behaviours::rotation::Target;
    let mut profiles = BTreeMap::new();
    for (name, module) in [
        ("own", ModuleKind::Collect),
        ("event", ModuleKind::NpcKiller),
        ("hour", ModuleKind::Patrol),
        ("gates", ModuleKind::Palladium),
    ] {
        let profile = Profile {
            module,
            working_map: Some(1),
            ..Profile::default()
        };
        profiles.insert(name.to_owned(), Arc::new(profile));
    }
    let hour = Brush {
        run: true,
        profile: Some("hour".into()),
        module: Some(ModuleKind::Quest),
        working_map: Some(8),
        label: String::new(),
    };
    let target = |profile: Option<&str>, module| Target {
        profile: profile.map(Into::into),
        module,
        hangar: None,
        reason: String::new(),
        rule: None,
        mode: None,
        by_command: false,
    };
    let event = "event".to_owned();
    let at = |rotation: Option<&Target>, event: Option<&String>, hour: Option<&Brush>| {
        let (name, p) = resolve(rotation, event, None, hour, "own", &profiles);
        (name, p.module, p.working_map)
    };
    let gates = target(Some("gates"), Some(ModuleKind::GalaxyGate));
    // The rotation's profile and module, over everything; its profile's own map.
    assert_eq!(
        at(Some(&gates), Some(&event), Some(&hour)),
        ("gates".into(), ModuleKind::GalaxyGate, Some(1))
    );
    // A rotation profile alone runs its own module, not the hour's.
    assert_eq!(
        at(Some(&target(Some("gates"), None)), None, Some(&hour)),
        ("gates".into(), ModuleKind::Palladium, Some(1))
    );
    // Farming with nothing set: the event's, then the hour's, then the account's own.
    let farming = target(None, None);
    assert_eq!(
        at(Some(&farming), Some(&event), Some(&hour)),
        ("event".into(), ModuleKind::Quest, Some(8))
    );
    assert_eq!(
        at(Some(&farming), None, Some(&hour)),
        ("hour".into(), ModuleKind::Quest, Some(8))
    );
    assert_eq!(
        at(None, None, None),
        ("own".into(), ModuleKind::Collect, Some(1))
    );
    // Farming's module, over the hour's; a profile that's gone falls through.
    assert_eq!(
        at(
            Some(&target(Some("gone"), Some(ModuleKind::Follow))),
            None,
            Some(&hour)
        ),
        ("hour".into(), ModuleKind::Follow, Some(8))
    );
    // A gate's fallback module over the hour's, under the rotation's.
    let instead = Some(ModuleKind::KillCollect);
    let module = |rotation| resolve(rotation, None, instead, Some(&hour), "own", &profiles).1;
    assert_eq!(module(None).module, ModuleKind::KillCollect);
    assert_eq!(module(Some(&gates)).module, ModuleKind::GalaxyGate);
}

#[tokio::test]
async fn a_gates_fallback_module_lasts_while_its_gate_is_out_and_its_module_configured() {
    use GateSource;
    use ModuleKind;
    use game::gates::{Instead, unavailable_until};
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let wall = unix_ms();
    let hour = 3600 * 1000;
    let gate = ModuleKind::GalaxyGate;
    let instead = Instead {
        module: ModuleKind::KillCollect,
        gave_up: gate,
        gate: "test_gate",
    };
    let set = |out_until: i64| {
        let mut state = fleet.state.lock().unwrap();
        let mut profiles = state.profiles.clone();
        Arc::make_mut(profiles.get_mut(DEFAULT_PROFILE).unwrap()).module = gate;
        profiles.insert("other".into(), Arc::default());
        state.profiles = profiles;
        let mark = unavailable_until("test_gate", out_until, GateSource::NoAttempts, wall);
        state
            .gates
            .entry(id.clone())
            .or_default()
            .apply(&mark, wall);
        state.live_mut(&id).module_override = Some(instead);
    };
    let kept = |at: i64| {
        let mut state = fleet.state.lock().unwrap();
        state.lapse_instead(&id, at);
        state.live[&id].module_override.is_some()
    };
    set(wall + hour);
    assert!(kept(wall));
    // The gate open again.
    assert!(!kept(wall + hour));
    // Another module configured (Auto Rotation's here).
    set(wall + hour);
    fleet.state.lock().unwrap().live_mut(&id).rotation = Some(game::behaviours::rotation::Target {
        profile: None,
        module: Some(ModuleKind::Patrol),
        hangar: None,
        reason: String::new(),
        rule: None,
        mode: None,
        by_command: false,
    });
    assert!(!kept(wall));
    fleet.state.lock().unwrap().live_mut(&id).rotation = None;
    // A profile picked by hand.
    set(wall + hour);
    fleet
        .call(Call::SetAccountProfile {
            id: id.clone(),
            profile: "other".into(),
        })
        .unwrap();
    assert!(!kept(wall));
    // Deleted with the account; on the next start, what's over and the accounts gone are
    // forgotten.
    fleet.state.lock().unwrap().live.remove(&id);
    fleet.call(Call::DeleteAccount { id: id.clone() }).unwrap();
    assert!(!fleet.state.lock().unwrap().gates.contains_key(&id));
    let other = create(&fleet, password(Some("pw"), AccountOptions::default()));
    {
        let mut state = fleet.state.lock().unwrap();
        let past = unavailable_until("test_gate", wall - 1, GateSource::NoAttempts, 0);
        let now = unavailable_until("test_gate", wall + hour, GateSource::NoAttempts, 0);
        state.gates.entry("gone".into()).or_default().gates =
            [("test_gate".into(), now.out.unwrap())].into();
        let mine = state.gates.entry(other.clone()).or_default();
        mine.gates = [
            ("old".into(), past.out.unwrap()),
            ("test_gate".into(), now.out.unwrap()),
        ]
        .into();
        fleet.save_gates(&state);
    }
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    let state = fleet.state.lock().unwrap();
    assert_eq!(state.gates.keys().collect::<Vec<_>>(), vec![&other]);
    assert_eq!(
        state.gates[&other].gates.keys().collect::<Vec<_>>(),
        vec!["test_gate"]
    );
}

#[tokio::test]
async fn rotation_plans_are_shared_renamed_and_deleted_with_their_accounts() {
    use crate::api::{AccountRotation, RotationPlan};
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let plan = RotationPlan {
        rules: Vec::new(),
        ..RotationPlan::default()
    };
    let save = |name: &str, plan: RotationPlan| {
        fleet.call(Call::SaveRotationPlan {
            name: name.into(),
            plan,
        })
    };
    save("evenings", plan.clone()).unwrap();
    // Every kind there, in order.
    let saved = fleet.state.lock().unwrap().rotation_plans["evenings"].clone();
    assert_eq!(saved, RotationPlan::default());
    let bad = RotationPlan {
        prime_time_from: "25:00".into(),
        ..plan.clone()
    };
    assert!(save("bad", bad).is_err());
    let rotation = |plan: Option<&str>, running| AccountRotation {
        plan: plan.map(Into::into),
        running,
        ..AccountRotation::default()
    };
    let set = |rotation| {
        fleet.call(Call::SetAccountRotation {
            id: id.clone(),
            rotation,
        })
    };
    assert!(set(rotation(Some("nope"), true)).is_err());
    assert!(set(rotation(None, true)).is_err());
    set(rotation(Some("evenings"), true)).unwrap();
    fleet
        .call(Call::RenameRotationPlan {
            name: "evenings".into(),
            to: "nights".into(),
        })
        .unwrap();
    assert_eq!(*view(&fleet, &id).rotation, rotation(Some("nights"), true));
    // Kept over a restart.
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    assert_eq!(*view(&fleet, &id).rotation, rotation(Some("nights"), true));
    fleet
        .call(Call::DeleteRotationPlan {
            name: "nights".into(),
        })
        .unwrap();
    assert_eq!(*view(&fleet, &id).rotation, rotation(None, false));
}

#[tokio::test]
async fn ship_commands_daily_reset_and_gate_timers_are_the_accounts() {
    use crate::api::{DailyReset, RotationMode, RuleKind};
    use GateSource;
    use game::gates::unavailable_until;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet
        .call(Call::ShipCommand {
            id: id.clone(),
            mode: RotationMode::PrimeTime,
        })
        .unwrap();
    let command = view(&fleet, &id).command.unwrap();
    assert_eq!(command.mode, RotationMode::PrimeTime);
    // Offline: nothing started.
    assert!(!view(&fleet, &id).running);
    let reset = DailyReset {
        hour: 7,
        server: false,
    };
    let set = |reset| {
        fleet.call(Call::SetDailyReset {
            id: id.clone(),
            reset,
        })
    };
    set(reset).unwrap();
    assert!(set(DailyReset { hour: 24, ..reset }).is_err());
    let wall = unix_ms();
    {
        let mut state = fleet.state.lock().unwrap();
        let mark = unavailable_until(
            "vortex_of_terror",
            wall + 3_600_000,
            GateSource::DailyDone,
            wall,
        );
        state.gates.get_mut(&id).unwrap().apply(&mark, wall);
    }
    assert!(
        view(&fleet, &id)
            .gates
            .gates
            .contains_key("vortex_of_terror")
    );
    let reset_timer = |kind| {
        fleet.call(Call::ResetGateTimer {
            id: id.clone(),
            kind,
        })
    };
    assert!(reset_timer(RuleKind::NpcEvent).is_err());
    reset_timer(RuleKind::VortexOfTerror).unwrap();
    // Kept over a restart: the reset hour; the command isn't.
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    let gates = view(&fleet, &id).gates;
    assert_eq!(gates.daily_reset, reset);
    assert!(gates.gates.is_empty());
    assert_eq!(view(&fleet, &id).command, None);
}

#[tokio::test]
async fn a_profile_renamed_is_followed_by_plans_and_ships_and_kept_while_named() {
    use crate::api::{AccountRotation, ModeTarget, RotationPlan};
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let call = |call| fleet.call(call);
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    for name in ["event", "spare"] {
        call(Call::CreateProfile {
            name: name.into(),
            from: None,
        })
        .unwrap();
    }
    let mut plan = RotationPlan::default();
    (plan.default_profile, plan.rules[2].profile) = (Some("event".into()), Some("event".into()));
    call(Call::SaveRotationPlan {
        name: "plan".into(),
        plan,
    })
    .unwrap();
    let ship = |profile: &str| ModeTarget {
        hangar: Some(7),
        profile: Some(profile.into()),
    };
    call(Call::SetAccountRotation {
        id: id.clone(),
        rotation: AccountRotation {
            farming: ship("event"),
            ..AccountRotation::default()
        },
    })
    .unwrap();
    call(Call::RenameProfile {
        name: "event".into(),
        to: "npc".into(),
    })
    .unwrap();
    let plan = fleet.state.lock().unwrap().rotation_plans["plan"].clone();
    assert_eq!(
        (
            plan.default_profile.as_deref(),
            plan.rules[2].profile.as_deref()
        ),
        (Some("npc"), Some("npc"))
    );
    assert_eq!(view(&fleet, &id).rotation.farming, ship("npc"));
    // Named by a plan or a ship: changed there first.
    let delete = |name: &str| call(Call::DeleteProfile { name: name.into() });
    call(Call::DeleteRotationPlan {
        name: "plan".into(),
    })
    .unwrap();
    assert!(
        delete("npc")
            .err()
            .unwrap()
            .message
            .contains("Auto Rotation ships")
    );
    call(Call::SetAccountRotation {
        id: id.clone(),
        rotation: AccountRotation::default(),
    })
    .unwrap();
    delete("npc").unwrap();
    let plan = RotationPlan {
        prime_time_profile: Some("spare".into()),
        ..RotationPlan::default()
    };
    call(Call::SaveRotationPlan {
        name: "other".into(),
        plan,
    })
    .unwrap();
    assert!(delete("spare").err().unwrap().message.contains("other"));
}

#[tokio::test]
async fn a_profile_renamed_is_followed_by_schedule_brushes_and_kept_while_brushed() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let call = |call| fleet.call(call);
    call(Call::CreateProfile {
        name: "event".into(),
        from: None,
    })
    .unwrap();
    let schedule = Schedule {
        brushes: vec![Brush {
            run: true,
            profile: Some("event".into()),
            ..Default::default()
        }],
        ..Schedule::default()
    };
    call(Call::SaveSchedule {
        name: "week".into(),
        schedule,
    })
    .unwrap();
    call(Call::RenameProfile {
        name: "event".into(),
        to: "npc".into(),
    })
    .unwrap();
    let brush = || fleet.state.lock().unwrap().schedules["week"].brushes[0].clone();
    assert_eq!(brush().profile.as_deref(), Some("npc"));
    let delete = || call(Call::DeleteProfile { name: "npc".into() });
    assert!(delete().err().unwrap().message.contains("Schedule week"));
    call(Call::DeleteSchedule {
        name: "week".into(),
    })
    .unwrap();
    delete().unwrap();
}

#[tokio::test]
async fn sign_in_lines_are_kept_under_the_account_id() {
    crate::replay::keep_lines_in_tests();
    let since = Instant::now();
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let lines = crate::replay::log_since(&id, since);
    assert!(lines.iter().any(|l| l.contains("signed in")), "{lines:?}");
}

#[tokio::test]
async fn a_deleted_account_takes_its_files_with_it() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let other = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let data = fleet.data.path().to_owned();
    let files = |id: &str| {
        [
            format!("ranges/{id}.json"),
            format!("bl_times/{id}.json"),
            format!("clan_payouts/{id}.json"),
            format!("backups/{id}/any/1.json"),
            format!("recordings/{id}-1712.rec"),
            format!("recordings/{id}-death-1712.log"),
        ]
    };
    for file in files(&id).iter().chain(&files(&other)) {
        let path = data.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }
    fleet.call(Call::DeleteAccount { id: id.clone() }).unwrap();
    for file in files(&id) {
        assert!(!data.join(&file).exists(), "{file}");
    }
    assert!(!data.join(format!("backups/{id}")).exists());
    for file in files(&other) {
        assert!(data.join(&file).exists(), "{file}");
    }
}

#[tokio::test]
async fn schedules_and_plans_rename_to_themselves_and_delete_only_what_is_there() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let call = |call| fleet.call(call);
    call(Call::SaveSchedule {
        name: "week".into(),
        schedule: Schedule::default(),
    })
    .unwrap();
    call(Call::SaveRotationPlan {
        name: "plan".into(),
        plan: RotationPlan::default(),
    })
    .unwrap();
    call(Call::RenameSchedule {
        name: "week".into(),
        to: "week".into(),
    })
    .unwrap();
    call(Call::RenameRotationPlan {
        name: "plan".into(),
        to: " plan ".into(),
    })
    .unwrap();
    let state = || fleet.state.lock().unwrap();
    assert!(state().schedules.contains_key("week"));
    assert!(state().rotation_plans.contains_key("plan"));
    let missing = |reply: Result<Reply, ApiError>| reply.err().unwrap().message;
    assert_eq!(
        missing(call(Call::DeleteSchedule {
            name: "gone".into()
        })),
        "No such schedule"
    );
    assert_eq!(
        missing(call(Call::DeleteRotationPlan {
            name: "gone".into()
        })),
        "No such plan"
    );
}

#[tokio::test]
async fn a_jump_to_another_server_rejoins_with_the_bot_running() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let connection = |fleet: &Fleet| {
        (fleet.state.lock().unwrap().live[&id].connection.as_ref())
            .map(|c| (c.number, c.events.started))
            .unwrap()
    };
    let (number, clock) = connection(&fleet);

    fleet.game_ended(&id, number, Problem::ServerChange(5));
    let account = view(&fleet, &id);
    assert_eq!(
        (account.status, account.problem),
        (AccountStatus::Connecting, None)
    );
    // Rejoining, the bot still runs: the UI offers to stop it.
    assert!(account.running);
    let account = settled(&fleet, &id).await;
    assert_eq!(
        account.status,
        AccountStatus::Running,
        "{:?}",
        account.problem
    );
    assert_eq!(account.session.unwrap().map_id, 5);
    // The new connection goes on with the account's clock, so the bot's times stay in order.
    assert_eq!(connection(&fleet).1, clock);
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn a_jump_whose_server_cant_be_reached_joins_again() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let number = (fleet.state.lock().unwrap().live[&id].connection.as_ref())
        .unwrap()
        .number;

    fleet.game_ended(&id, number, Problem::ServerChange(13));
    let problem = until_some("the join to fail", || view(&fleet, &id).problem).await;
    let account = view(&fleet, &id);
    assert_eq!(account.status, AccountStatus::Connecting, "{problem}");
    assert!(account.running);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn a_dock_switch_and_a_stay_at_the_dock_go_on_after_a_map_change_or_reconnect() {
    use game::manual::ByHand;
    use game::world::DockSwitch;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let events = |fleet: &Fleet| {
        let state = fleet.state.lock().unwrap();
        let c = state.live[&id].connection.as_ref().unwrap();
        (c.number, Arc::clone(&c.events))
    };
    let (number, first) = events(&fleet);
    let now = first.now();
    let switch = DockSwitch {
        ship: 7,
        loot: "ship_vengeance".into(),
        since: now,
    };
    let stay = ByHand::Dock {
        asked: now,
        until: None,
    };
    {
        let mut world = first.world();
        world.dock_switch = Some(switch.clone());
        world.by_hand = Some(stay);
    }

    // Through a gate: another server, a new connection and world, the same asks.
    fleet.game_ended(&id, number, Problem::ServerChange(5));
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let (number, second) = events(&fleet);
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.world().dock_switch, Some(switch.clone()));
    assert_eq!(second.world().by_hand, Some(stay));

    // Lost in the middle: kept while joining again.
    fleet.game_ended(&id, number, Problem::Closed);
    {
        let state = fleet.state.lock().unwrap();
        let live = &state.live[&id];
        assert!(live.connection.is_none());
        assert_eq!(live.carried.dock_switch, Some(switch));
        assert_eq!(live.carried.dock_stay, Some(stay));
    }

    // The bot stopped: the switch goes with it; the stay (stopped bots dock too) stays.
    fleet.call(Call::StopAccount { id: id.clone() }).unwrap();
    {
        let state = fleet.state.lock().unwrap();
        let live = &state.live[&id];
        assert_eq!(live.carried.dock_switch, None);
        assert_eq!(live.carried.dock_stay, Some(stay));
    }
    fleet
        .call(Call::DisconnectAccount { id: id.clone() })
        .unwrap();
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn a_patch_changes_only_its_settings_and_a_stale_full_save_is_refused() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let named = |fleet: &Fleet| {
        let state = fleet.state.lock().unwrap();
        let p = (state.named_profiles().into_iter())
            .find(|p| p.name == DEFAULT_PROFILE)
            .unwrap();
        (p.profile, p.revision)
    };
    let (old, rev) = named(&fleet);
    // A patch (one setting, and an NPC row whose name has dots) leaves the rest.
    let set = |path: &[&str], value: serde_json::Value| crate::api::ProfileSet {
        path: path.iter().map(|s| s.to_string()).collect(),
        value,
    };
    fleet
        .call(Call::PatchProfile {
            name: DEFAULT_PROFILE.into(),
            set: vec![
                set(&["autoCpu", "enabled"], serde_json::json!(true)),
                set(
                    &["npcKiller", "npcs", "..::{ Boss Sibelon }::.."],
                    serde_json::to_value(crate::api::NpcRow {
                        radius: 570,
                        ..crate::api::NpcRow::default()
                    })
                    .unwrap(),
                ),
            ],
        })
        .unwrap();
    let (now, after) = named(&fleet);
    assert!(now.auto_cpu.enabled && after > rev);
    assert_eq!(now.npc_killer.npcs["..::{ Boss Sibelon }::.."].radius, 570);
    assert_eq!(now.roaming, old.roaming);
    // A full save based on the old revision: refused, the patch kept.
    let stale = fleet.call(Call::UpdateProfile {
        name: DEFAULT_PROFILE.into(),
        profile: Box::new(old.clone()),
        revision: Some(rev),
    });
    assert!(stale.is_err_and(|e| e.message.contains("changed elsewhere")));
    assert!(named(&fleet).0.auto_cpu.enabled);
    // On the current one: saved. A setting that isn't there: refused.
    fleet
        .call(Call::UpdateProfile {
            name: DEFAULT_PROFILE.into(),
            profile: Box::new(old),
            revision: Some(after),
        })
        .unwrap();
    assert!(
        fleet
            .call(Call::PatchProfile {
                name: DEFAULT_PROFILE.into(),
                set: vec![set(&["noSuch", "thing"], serde_json::json!(1))],
            })
            .is_err()
    );
}

#[tokio::test]
async fn a_failed_login_says_why() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("wrong"), AccountOptions::default()));
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    let account = settled(&fleet, &id).await;
    assert_eq!(account.status, AccountStatus::Offline);
    assert!(account.problem.unwrap().contains("rejected"));
}

#[tokio::test]
async fn a_bot_to_run_tries_on_when_its_first_sign_in_cant_reach_the_game() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("offline"), AccountOptions::default()));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    let account = until_some("the sign-in to fail", || {
        Some(view(&fleet, &id)).filter(|a| a.problem.is_some())
    })
    .await;
    assert_eq!(account.status, AccountStatus::Connecting);
    assert!(account.problem.unwrap().contains("dns error"));
    let live = &fleet.state.lock().unwrap().live[&id];
    assert!(live.running && live.task.is_some());
}

#[tokio::test]
async fn the_session_is_kept_until_the_login_changes() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    settled(&fleet, &id).await;
    let session = |fleet: &Fleet| {
        fleet
            .state
            .lock()
            .unwrap()
            .find(&id)
            .unwrap()
            .session
            .clone()
    };
    assert!(session(&fleet).is_some_and(|s| s.dosid == "fresh"));

    // It survives a restart (closed at once: asked twice).
    for _ in 0..2 {
        fleet
            .call(Call::DisconnectAccount { id: id.clone() })
            .unwrap();
    }
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    assert!(session(&fleet).is_some());

    // Renaming keeps it; a new password drops it.
    let mut renamed = password(None, AccountOptions::default());
    renamed.name = "Renamed".into();
    fleet
        .call(Call::UpdateAccount {
            id: id.clone(),
            account: renamed,
        })
        .unwrap();
    assert!(session(&fleet).is_some());
    let new_password = password(Some("new"), AccountOptions::default());
    fleet
        .call(Call::UpdateAccount {
            id: id.clone(),
            account: new_password,
        })
        .unwrap();
    assert!(session(&fleet).is_none());
}

#[tokio::test]
async fn an_expired_session_id_asks_for_a_new_one() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let account = AccountInput {
        name: "Alt".into(),
        server: Some(Server::De4),
        login: LoginInput::Sid {
            sid: Some("old".into()),
        },
        options: AccountOptions::default(),
        proxy: None,
        profile: DEFAULT_PROFILE.into(),
        group: None,
    };
    let id = create(&fleet, account);
    fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
    let account = settled(&fleet, &id).await;
    assert_eq!(
        account.problem.as_deref(),
        Some("The session id expired: paste a new one.")
    );
}

#[tokio::test]
async fn launch_connects_and_starts_as_set() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let both = AccountOptions {
        connect_on_launch: true,
        start_on_connect: true,
        ..Default::default()
    };
    let auto = create(&fleet, password(Some("pw"), both));
    let manual = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet.launch();
    assert_eq!(settled(&fleet, &auto).await.status, AccountStatus::Running);
    assert_eq!(view(&fleet, &manual).status, AccountStatus::Offline);
}

#[tokio::test]
async fn a_timed_logout_outlasts_a_restart() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let options = AccountOptions {
        connect_on_launch: true,
        ..Default::default()
    };
    let id = create(&fleet, password(Some("pw"), options));
    fleet.call(Call::StartAccount { id: id.clone() }).unwrap();
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    let connection = (fleet.state.lock().unwrap().live[&id].connection.as_ref())
        .map(|c| c.number)
        .unwrap();
    let log_out = game::bot::FleetAsk::LogOut {
        why: "pushed".into(),
        minutes: 30,
    };
    fleet.asked(&id, connection, log_out);
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Offline);
    drop(fleet);

    // Restarted: still out, connect on launch or not, until the 30 minutes are up.
    let fleet = fleet_at(&dir).await;
    fleet.launch();
    {
        let state = fleet.state.lock().unwrap();
        let hold = &state.holds[&id];
        assert!(matches!(hold.why, HoldWhy::AntiPush) && hold.resume);
        let left = hold.until.unwrap() - Instant::now();
        assert!(left > Duration::from_secs(29 * 60) && left <= Duration::from_secs(30 * 60));
    }
    assert_eq!(view(&fleet, &id).status, AccountStatus::Offline);
    drop(fleet);

    // Over while the app was off: back at launch, the bot running again.
    let data = DataDir::open(&dir).unwrap();
    let mut file: HoldsFile = data.read_json(HOLDS_FILE).unwrap().unwrap();
    file.accounts.get_mut(&id).unwrap().until_ms = unix_ms() - 1000;
    data.write_json(HOLDS_FILE, &file).unwrap();
    drop(data);
    let fleet = fleet_at(&dir).await;
    fleet.launch();
    until("the account back", || {
        view(&fleet, &id).status == AccountStatus::Running
    })
    .await;
    assert!(fleet.state.lock().unwrap().holds.is_empty());
    let data = &fleet.data;
    assert!(
        data.read_json::<HoldsFile>(HOLDS_FILE)
            .unwrap()
            .unwrap()
            .accounts
            .is_empty()
    );
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

#[tokio::test]
async fn the_stats_outlast_a_restart_but_not_a_reset_or_removal() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let kept = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let removed = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let earned = orbiter_protocol::Message::LegacyModule(orbiter_protocol::LegacyModule {
        message: "0|LM|ST|CRE|200|1200".into(),
    });
    for id in [&kept, &removed] {
        let mut state = fleet.state.lock().unwrap();
        let mut stats = state.stats.entry(id.clone()).or_default().lock().unwrap();
        stats.apply(&game::world::World::default(), &earned, 0);
        stats.tick(1000);
        stats.tick(1500);
    }
    fleet.save_stats();
    drop(fleet);

    let stats = |fleet: &Fleet, id: &str| {
        let state = fleet.state.lock().unwrap();
        state.stats.get(id).map(|s| s.lock().unwrap().clone())
    };
    let fleet = fleet_at(&dir).await;
    let restored = stats(&fleet, &kept).unwrap();
    assert_eq!((restored.runtime, restored.credits.earned), (500, 200));
    assert_eq!(stats(&fleet, &removed).unwrap().runtime, 500);
    // The bot's first tick after the restart: the downtime isn't runtime, what follows is.
    {
        let state = fleet.state.lock().unwrap();
        let mut stats = state.stats[&kept].lock().unwrap();
        stats.tick(9_000_000);
        stats.tick(9_000_400);
        assert_eq!(stats.runtime, 900);
    }

    // Reset and removal are saved at once; an account gone from the accounts isn't restored.
    fleet.call(Call::ResetStats { id: kept.clone() }).unwrap();
    fleet
        .call(Call::DeleteAccount {
            id: removed.clone(),
        })
        .unwrap();
    let saved: StatsFile = fleet.data.read_json(STATS_FILE).unwrap().unwrap();
    assert_eq!(saved.accounts.keys().collect::<Vec<_>>(), [&kept]);
    assert_eq!(saved.accounts[&kept], game::stats::Stats::default());
    let mut file = saved;
    file.accounts.insert("gone".into(), restored);
    fleet.data.write_json(STATS_FILE, &file).unwrap();
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    assert_eq!(stats(&fleet, &kept), Some(game::stats::Stats::default()));
    assert_eq!(stats(&fleet, &removed), None);
    assert_eq!(stats(&fleet, "gone"), None);
}

#[tokio::test]
async fn the_clan_read_outlasts_a_restart_but_not_leaving_or_removal() {
    use game::connection::Events as _;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let removed = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let events = |fleet: &Fleet, id: &str| {
        let state = fleet.state.lock().unwrap();
        Arc::clone(&state.live[id].connection.as_ref().unwrap().events)
    };
    let online = async |fleet: &Arc<Fleet>, id: &String| {
        fleet.call(Call::ConnectAccount { id: id.clone() }).unwrap();
        assert_eq!(settled(fleet, id).await.status, AccountStatus::Online);
    };
    let file = |id: &str| format!("clan/{id}.json");
    let record = Message::LoginInitClanCommand(orbiter_protocol::LoginInitClanCommand {
        clanAllInfoCommand: Some(Box::new(orbiter_protocol::ClanAllInfoCommand {
            clanInfoCommand: Some(Box::new(orbiter_protocol::ClanInfoCommand {
                clanId: 77,
                clanTag: "ORB".into(),
                ..Default::default()
            })),
            ..Default::default()
        })),
    });
    // A record read is saved at once, read at a unix time.
    for id in [&id, &removed] {
        online(&fleet, id).await;
        events(&fleet, id).message(&record);
        let saved: game::clan::Saved = fleet.data.read_json(&file(id)).unwrap().unwrap();
        let at = saved.record.unwrap().at;
        assert!((unix_ms() - 1_000..=unix_ms()).contains(&at));
    }
    (fleet.call(Call::DisconnectAccount {
        id: removed.clone(),
    }))
    .unwrap();
    settled(&fleet, &removed).await;
    fleet
        .call(Call::DeleteAccount {
            id: removed.clone(),
        })
        .unwrap();
    assert!(
        fleet
            .data
            .read_json::<game::clan::Saved>(&file(&removed))
            .unwrap()
            .is_none()
    );
    // As if read an hour ago.
    let mut saved: game::clan::Saved = fleet.data.read_json(&file(&id)).unwrap().unwrap();
    saved.record.as_mut().unwrap().at = unix_ms() - 3_600_000;
    fleet.data.write_json(&file(&id), &saved).unwrap();
    drop(fleet);

    // Restarted: the first connection has it, an hour old.
    let fleet = fleet_at(&dir).await;
    online(&fleet, &id).await;
    let events = events(&fleet, &id);
    let (tag, age) = {
        let world = events.world();
        let r = world.clan.record.as_ref().unwrap();
        (r.tag.clone(), (events.now() as i64 - r.at) / 1000)
    };
    assert_eq!(tag, "ORB");
    assert!((3_599..=3_601).contains(&age), "{age}");
    // Leaving the clan: the file goes.
    events.message(&Message::LeaveClanCommand(
        orbiter_protocol::LeaveClanCommand {
            success: true,
            ..Default::default()
        },
    ));
    assert!(
        fleet
            .data
            .read_json::<game::clan::Saved>(&file(&id))
            .unwrap()
            .is_none()
    );
    fleet.call(Call::DisconnectAccount { id }).unwrap();
}

fn bulk(fleet: &Arc<Fleet>, ids: &[&String], action: BulkAction) -> String {
    let ids = ids.iter().map(|id| (*id).clone()).collect();
    match fleet.call(Call::Bulk { ids, action }).unwrap() {
        Reply::Bulk { report } => report,
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn a_fleet_group_is_formed_handed_on_and_only_kept_ones_outlast_the_app() {
    use crate::api::{GroupAction, PactMember};
    use crate::game::behaviours::group::PactRole;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let ids: Vec<String> = ["A", "B", "C"]
        .into_iter()
        .map(|name| {
            let mut account = password(Some("pw"), AccountOptions::default());
            account.name = name.into();
            create(&fleet, account)
        })
        .collect();
    let online = |fleet: &Fleet| {
        let mut state = fleet.state.lock().unwrap();
        for (user, id) in (10..).zip(&ids) {
            let live = state.live_mut(id);
            live.status = Status::Online;
            let session = GameSession {
                instance_id: 0,
                mini_client: true,
                user_id: user.to_string(),
                session_id: "s".into(),
                map_id: 1,
                map_server: String::new(),
                hangars: Vec::new(),
            };
            live.session = Some(("de2".into(), session));
        }
    };
    online(&fleet);
    fleet.call(Call::FormGroup { ids: ids.clone() }).unwrap();
    let role = |fleet: &Fleet, id: &str| fleet.state.lock().unwrap().pact_role(id);
    let b_role = PactRole {
        leader: 10,
        members: vec![11, 12],
    };
    assert_eq!(role(&fleet, &ids[1]), Some(b_role));
    let pact = view(&fleet, &ids[0]).pact.unwrap();
    assert!(!pact.keep);
    assert_eq!(
        pact.members.iter().map(|m| m.id).collect::<Vec<_>>(),
        [11, 12]
    );
    // B leaves: out of it. The lead to C: the pact goes with it, A a member.
    let follow = |action: GroupAction, id: &str| {
        let mut state = fleet.state.lock().unwrap();
        fleet.pact_follows(&mut state, id, &action).unwrap();
    };
    follow(GroupAction::Leave, &ids[1]);
    assert_eq!(role(&fleet, &ids[1]), None);
    follow(GroupAction::Lead { member: 12 }, &ids[0]);
    assert_eq!(view(&fleet, &ids[0]).pact, None);
    let pact = view(&fleet, &ids[2]).pact.unwrap();
    assert_eq!(
        pact.members,
        [PactMember {
            id: 10,
            name: String::new()
        }]
    );
    // Formed once, it lapses; kept, it doesn't, and outlasts the app.
    {
        let mut state = fleet.state.lock().unwrap();
        let long_ago = Instant::now()
            .checked_sub(Duration::from_secs(121))
            .unwrap();
        state.pact_since.insert(ids[2].clone(), long_ago);
        fleet.settle_pact(&mut state, &ids[2]);
    }
    assert_eq!(view(&fleet, &ids[2]).pact, None);
    fleet
        .call(Call::AddToGroup {
            id: ids[0].clone(),
            account: ids[1].clone(),
        })
        .unwrap();
    fleet
        .call(Call::AddToGroup {
            id: ids[2].clone(),
            account: ids[1].clone(),
        })
        .unwrap();
    // In one group at a time.
    assert_eq!(view(&fleet, &ids[0]).pact, None);
    fleet
        .call(Call::KeepGroup {
            id: ids[2].clone(),
            keep: true,
        })
        .unwrap();
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    online(&fleet);
    assert_eq!(view(&fleet, &ids[0]).pact, None);
    let kept = view(&fleet, &ids[2]).pact.unwrap();
    assert!(kept.keep);
    assert_eq!(role(&fleet, &ids[1]).map(|r| r.leader), Some(12));
}

#[tokio::test]
async fn groups_are_saved_and_a_deleted_one_ungroups_its_accounts() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let a = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let b = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let new = |name: &str| match fleet
        .call(Call::CreateAccountGroup {
            name: name.into(),
            colour: "#3fb97a".into(),
        })
        .unwrap()
    {
        Reply::CreateAccountGroup { id } => id,
        _ => unreachable!(),
    };
    let (farm, gates) = (new("Farm"), new("Gates"));
    fleet
        .call(Call::SetAccountGroup {
            ids: vec![a.clone(), b.clone()],
            group: Some(farm.clone()),
        })
        .unwrap();
    fleet
        .call(Call::ReorderAccountGroups {
            ids: vec![gates.clone(), farm.clone()],
        })
        .unwrap();
    fleet
        .call(Call::ReorderAccounts {
            ids: vec![b.clone(), a.clone()],
        })
        .unwrap();
    assert!(
        fleet
            .call(Call::SetAccountGroup {
                ids: vec![a.clone()],
                group: Some("gone".into()),
            })
            .is_err()
    );
    drop(fleet);
    let fleet = fleet_at(&dir).await;
    {
        let state = fleet.state.lock().unwrap();
        let names: Vec<_> = state.groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["Gates", "Farm"]);
        let order: Vec<_> = state.accounts.iter().map(|a| &a.id).collect();
        assert_eq!(order, [&b, &a]);
    }
    assert_eq!(view(&fleet, &a).group.as_ref(), Some(&farm));
    fleet
        .call(Call::DeleteAccountGroup { id: farm.clone() })
        .unwrap();
    assert_eq!(view(&fleet, &a).group, None);
    assert_eq!(view(&fleet, &b).group, None);
}

#[tokio::test]
async fn bulk_flags_and_profiles_change_each_account() {
    use crate::api::{BulkAction, BulkFlag};
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let plain = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let proxied = create(&fleet, with_proxy("Alt", "alt", "pw2", "ppw"));
    let both = [&plain, &proxied];
    let flag = |flag, on| BulkAction::Flag { flag, on };
    assert_eq!(
        bulk(&fleet, &both, flag(BulkFlag::AutoStart, true)),
        "2/2 Auto start: on"
    );
    assert!(view(&fleet, &plain).options.start_on_connect);
    assert_eq!(
        bulk(&fleet, &both, flag(BulkFlag::Proxy, false)),
        "1/2 Proxy: off - 1 refused (no proxy)"
    );
    // Off keeps the proxy, and its connections go without it.
    let off = view(&fleet, &proxied).proxy.unwrap();
    assert!(!off.enabled && off.has_password);
    assert!(saved(&fleet, "Alt").route().is_none());
    bulk(&fleet, &both, flag(BulkFlag::Proxy, true));
    assert!(saved(&fleet, "Alt").route().is_some());

    fleet
        .call(Call::CreateProfile {
            name: "gates".into(),
            from: None,
        })
        .unwrap();
    let to = BulkAction::SetProfile {
        profile: "gates".into(),
    };
    assert_eq!(bulk(&fleet, &both, to), "2/2 set to gates");
    assert_eq!(view(&fleet, &proxied).profile, "gates");
    let module = ModuleKind::NpcKiller;
    assert_eq!(
        bulk(&fleet, &[&plain], BulkAction::SetModule { module }),
        "1/1 set to NPC Killer"
    );
    assert_eq!(view(&fleet, &proxied).module, module);
    assert_eq!(
        bulk(&fleet, &both, BulkAction::Scheduler { on: true }),
        "0/2 schedulers started - 2 refused (no schedule or not loaded)"
    );
    assert_eq!(
        bulk(&fleet, &both, BulkAction::Stop {}),
        "0 stopped, 2 skipped: not connected"
    );
}

#[tokio::test]
async fn every_account_on_a_profile_shows_its_new_module() {
    use crate::api::{BulkAction, ModuleKind};
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let a = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let b = create(&fleet, with_proxy("Alt", "alt", "pw2", "ppw"));
    let mut events = fleet.subscribe().events;
    let shown = |events: &mut broadcast::Receiver<Event>| {
        let mut modules = BTreeMap::new();
        while let Ok(event) = events.try_recv() {
            if let Event::Account(account) = event {
                modules.insert(account.view.id.clone(), account.view.module);
            }
        }
        modules
    };
    let module = ModuleKind::NpcKiller;
    bulk(&fleet, &[&a], BulkAction::SetModule { module });
    assert_eq!(shown(&mut events).get(&b), Some(&module));
    let mut profile = Profile::clone(&fleet.state.lock().unwrap().profiles[DEFAULT_PROFILE]);
    profile.module = ModuleKind::Collect;
    fleet
        .call(Call::UpdateProfile {
            name: DEFAULT_PROFILE.into(),
            profile: Box::new(profile),
            revision: None,
        })
        .unwrap();
    let modules = shown(&mut events);
    assert_eq!(modules.get(&a), Some(&ModuleKind::Collect));
    assert_eq!(modules.get(&b), Some(&ModuleKind::Collect));
}

#[tokio::test]
async fn a_bulk_scheduler_switch_applies_at_once() {
    use BulkAction;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    fleet
        .call(Call::SaveSchedule {
            name: "week".into(),
            schedule: Schedule::default(),
        })
        .unwrap();
    let mut profile = Profile::default();
    profile.scheduler.schedule = Some("week".into());
    profile.scheduler.logout_when_off = false;
    fleet
        .call(Call::UpdateProfile {
            name: DEFAULT_PROFILE.into(),
            profile: Box::new(profile),
            revision: None,
        })
        .unwrap();
    let scheduled = || fleet.state.lock().unwrap().scheduled.contains_key(&id);
    assert!(!scheduled());
    bulk(&fleet, &[&id], BulkAction::Scheduler { on: true });
    assert!(scheduled());
    bulk(&fleet, &[&id], BulkAction::Scheduler { on: false });
    assert!(!scheduled());
}

#[tokio::test]
async fn a_renamed_profile_upserts_each_account_once() {
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    let other = create(&fleet, with_proxy("Alt", "alt", "pw2", "ppw"));
    {
        let mut state = fleet.state.lock().unwrap();
        for account in &mut state.accounts {
            account.rotation.farming.profile = Some(DEFAULT_PROFILE.into());
        }
    }
    let mut events = fleet.subscribe().events;
    fleet
        .call(Call::RenameProfile {
            name: DEFAULT_PROFILE.into(),
            to: "main".into(),
        })
        .unwrap();
    let mut upserted = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Account(account) = event {
            upserted.push(account.view.id.clone());
        }
    }
    upserted.sort();
    let mut both = vec![id, other];
    both.sort();
    assert_eq!(upserted, both);
}

#[tokio::test]
async fn bulk_start_logs_in_and_disconnect_closes_at_once() {
    use BulkAction;
    let dir = TestDir::new();
    let fleet = fleet_at(&dir).await;
    let id = create(&fleet, password(Some("pw"), AccountOptions::default()));
    assert_eq!(
        bulk(&fleet, &[&id], BulkAction::Start { stagger: 10 }),
        "1 started"
    );
    assert_eq!(settled(&fleet, &id).await.status, AccountStatus::Running);
    assert_eq!(
        bulk(&fleet, &[&id], BulkAction::Disconnect {}),
        "1 disconnecting"
    );
    assert_eq!(view(&fleet, &id).status, AccountStatus::Offline);
}
