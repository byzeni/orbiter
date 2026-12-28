//! The bot's [`Orders`] as the messages the client would send.

use orbiter_protocol::{
    AssemblyBuildRequest, AssemblyCollectAllRequest, AssemblyCollectRequest,
    AttackAbortLaserRequest, AttackLaserRequest, AttackRocketRequest, AuctionBidRequest,
    AuctionListRequest, Birthday2025ClaimRequest, Birthday2025GateEnterRequest,
    Birthday2025PointRewardRequest, CaptainActionRequest, ChangeLeaderRequest,
    DispatchCollectGateRewardRequest, DispatchCollectRetrieverRequest, DispatchGetGateListRequest,
    DispatchGetRetrieverListCommandStatusType, DispatchGetRetrieverListRequest,
    DispatchInstantCompleteRequest, DispatchSendGateRequest, DispatchSendRetrieverRequest,
    GalaxyGateBuilderInfoRequest, GalaxyGateBuilderMultiEnergyRequest,
    GalaxyGateBuilderSetupGateRequest, GroupInvitationBlockToggleRequest, GroupInvitationRequest,
    HangarListRequest, HangarShipActivateShipRequest, HangarShipClearConfigRequest,
    HangarShipEquipmentRequest, HangarShipLoadConfigRequest, HangarShipMoveItemsRequest,
    HangarShipSaveConfigRequest, HarvestRequest, InstantRepairRequest, InvitationAcceptRequest,
    InvitationCreationRequest, InvitationMode, InvitationModeModule, InvitationModeRequest,
    InvitationRejectRequest, JumpRequest, KickMemberRequest, KillScreenOptionTypeModule,
    KillScreenRepairRequest, LabItem, LabItemModule, LabUpdateItemRequest, LabUpdateRequest,
    LeaveGroupRequest, LegacyModule, LoginRequest, LogoutCancelRequest, MenuActionRequest,
    MenuActionRequestActionType, Message, OreCountModule, OreType, OreTypeModule,
    PetGearActivationRequest, PetGearType, PetGearTypeModule, PetRequest, PetRequestType,
    ShipSelectRequest, SourceType, SynthesisInventoryRequest, TradeRequest, TradeSellOreRequest,
    TrinityTrialsClaimPassRewardRequest, TrinityTrialsDropLevelOptionalRequest,
    TrinityTrialsGateEnterRequest, TrinityTrialsUIRequest, UIWindowUpdateRequest,
    VoyagersGateEnterRequest, VoyagersUIRequest,
};

use super::*;

/// The messages `orders` come to. A move goes around obstacles, waypoint by waypoint (see
/// [`pathfinder::steer`]), through the world's flight plan (which the map shows); one to about
/// where the hero already flies, or to about where it is, isn't sent. The connection sends at
/// most one move every 200 ms, as the client does.
pub fn send(orders: Orders, world: &mut World, profile: &Profile, now: Ms) -> Vec<Message> {
    let mut sent = Vec::new();
    // The logout window: cancelled, then closed; opened, then its
    // logout button (see `connection::logout_request`).
    if orders.cancel_logout {
        sent.push(Message::LogoutCancelRequest(LogoutCancelRequest {}));
        sent.push(logout_window(false));
    }
    // A move to where the hero is stops it.
    if orders.stop
        && let Some(here) = world.hero_at(now)
    {
        world.route = None;
        sent.extend(
            world
                .move_hero(here.0, here.1, now)
                .map(Message::MoveRequest),
        );
    }
    if orders.logout {
        sent.push(logout_window(true));
        sent.push(logout_request());
    }
    // The kill screen's answer, with the login the client sends along; the connection fills in
    // the session, and who it is when joined dead with no hero yet.
    if let Some(kind) = orders.revive {
        let hero = world.hero.as_ref();
        sent.push(Message::KillScreenRepairRequest(KillScreenRepairRequest {
            selection: Some(Box::new(KillScreenOptionTypeModule {
                repairTypeValue: kind,
            })),
            requestModule: Some(Box::new(LoginRequest {
                userID: hero.map_or(0, |h| h.user_id),
                factionID: hero.map_or(0, |h| i16::try_from(h.faction).unwrap_or(0)),
                ..Default::default()
            })),
        }));
    }
    if let Some(dock) = orders.instant_repair {
        sent.push(requests::asset(dock));
        sent.push(Message::InstantRepairRequest(InstantRepairRequest {
            repairAssetId: dock,
        }));
    }
    if orders.stop_firing && world.attacking.is_some() {
        sent.push(Message::AttackAbortLaserRequest(AttackAbortLaserRequest {}));
    }
    sent.extend(orders.dispatch.into_iter().flat_map(dispatch_messages));
    sent.extend(orders.windows.into_iter().flat_map(window_shown));
    sent.extend(orders.assembly.into_iter().map(assembly_message));
    for order in &orders.shop {
        if let ShopOrder::Buy { loot, .. } = order {
            // A refusal comes without the item's id: it's this one's.
            world.shop.asked = Some(loot.clone());
        }
    }
    sent.extend(orders.shop.into_iter().map(ShopOrder::message));
    sent.extend(orders.equip.into_iter().map(equip_message));
    if let Some(giver) = orders.quest_giver {
        sent.push(requests::asset(giver));
        sent.push(Message::QuestGiverApproachedRequest(
            orbiter_protocol::QuestGiverApproachedRequest {
                questGiverId: giver,
            },
        ));
    }
    sent.extend(orders.requests);
    sent.extend(orders.auction.into_iter().map(auction_message));
    sent.extend(orders.gg.map(gg_message));
    sent.extend(orders.gate_dispatch.into_iter().map(gate_message));
    sent.extend(orders.nova.map(nova_message));
    sent.extend(orders.trinity.into_iter().map(trinity_message));
    sent.extend(orders.voyagers.map(voyagers_message));
    sent.extend(orders.fiesta.into_iter().map(fiesta_message));
    sent.extend(orders.expedition.into_iter().map(ExpeditionOrder::message));
    sent.extend(orders.clan.into_iter().map(clan_message));
    for order in orders.skylab {
        if let SkylabOrder::Transport { .. } = order
            && let Some(why) = crate::game::tasks::skylab::no_transport(world, profile, now)
        {
            tracing::warn!("skylab: transport not sent: {why}");
            world.skylab.transport_held = Some(now);
            continue;
        }
        sent.extend(skylab_messages(order, &mut world.skylab, now));
    }
    if let Some(order) = orders.lab {
        sent.extend(lab_messages(order));
    }
    sent.extend(orders.group.into_iter().map(group_message));
    // At a refinery: the trade opened, an ore's whole stack sold.
    if let Some(refinery) = orders.trade {
        sent.push(requests::asset(refinery));
        sent.push(Message::TradeRequest(TradeRequest {}));
    }
    if let Some((ore, count)) = orders.sell_ore
        && let Ok(ore) = OreType::from_i16(i16::try_from(ore).unwrap_or(-1))
    {
        sent.push(Message::TradeSellOreRequest(TradeSellOreRequest {
            toSell: Some(Box::new(OreCountModule {
                oreType: Some(Box::new(OreTypeModule { typeValue: ore })),
                count,
            })),
        }));
    }
    // The config switch; the connection adds the session.
    if let Some(config) = orders.config
        && let Some(hero) = &world.hero
    {
        sent.push(Message::LegacyModule(LegacyModule {
            message: format!("S|CFG|{config}|{}|", hero.user_id),
        }));
    }
    for item in orders.use_buttons {
        sent.push(requests::button(item));
    }
    for message in orders.legacy {
        sent.push(Message::LegacyModule(LegacyModule { message }));
    }
    // From the item bar: a one-shot item is activated,
    // a switch selected.
    for item in orders.use_items {
        let one_shot = world.menu.get(&item).is_some_and(|i| i.one_shot);
        sent.push(Message::MenuActionRequest(MenuActionRequest {
            menuItemId: item,
            actionType: if one_shot {
                MenuActionRequestActionType::ACTIVATE
            } else {
                MenuActionRequestActionType::SELECT
            },
            sourceType: SourceType::ITEM_BAR,
        }));
    }
    // The client's jump key (`KeyBoardExecuteEvent.JumpGate`): an empty request; the server
    // takes the gate the ship is at. Never while the server has the gate cooling down
    // (`World::jump_blocked_until`), whichever part of the bot asks.
    if orders.jump && now >= world.jump_blocked_until {
        sent.push(Message::JumpRequest(JumpRequest {}));
    }
    if let Some(entity) = (orders.forget_retries).and_then(|hash| world.entities.get_mut(&hash)) {
        entity.retries = 0;
    }
    // An ore is harvested, a box collected.
    if let Some(hash) = orders.collect {
        let ore = world.entities.get(&hash).is_some_and(|e| e.kind == "ore");
        if ore {
            world.note_collect(&hash, now);
            sent.push(Message::HarvestRequest(HarvestRequest { itemHash: hash }));
        } else if let Some(request) = collect_request(world, &hash, now) {
            world.note_collect(&hash, now);
            sent.push(Message::CollectBoxRequest(request));
        }
    }
    if let Some(to) = orders.out_of_map
        && world
            .hero
            .as_ref()
            .is_some_and(|h| distance(h.motion.to, to) > SAME_TARGET)
    {
        sent.extend(
            world
                .move_hero_out(to.0, to.1, now)
                .map(Message::MoveRequest),
        );
    }
    if let Some(to) = orders
        .move_to
        .filter(|_| orders.out_of_map.is_none())
        .and_then(|to| pathfinder::steer(world, profile, to, now))
        && let Some(hero) = &world.hero
    {
        let near = |(x, y): (i32, i32), limit: f64| distance((x, y), to) <= limit;
        let flying = hero.motion.moving(now);
        if !((flying && near(hero.motion.to, SAME_TARGET)) || near(hero.motion.at(now), HERE)) {
            sent.extend(world.move_hero(to.0, to.1, now).map(Message::MoveRequest));
        }
    }
    // Lock, then fire, as the Unity client: the lock's radius is its
    // ship's, the laser request's y 0 and its x never a multiple of 3.
    if let Some(lock) = orders.select {
        sent.push(Message::ShipSelectRequest(ShipSelectRequest {
            targetId: lock.target,
            targetX: lock.target_x,
            targetY: lock.target_y,
            posX: lock.pos_x,
            posY: lock.pos_y,
            clickX: lock.click_x,
            clickY: lock.click_y,
            radius: 60,
        }));
    }
    // The server doesn't confirm a gear it switches to; a gear asked for is on until a
    // `PetGearSelectCommand` says otherwise, not asked for again and again.
    for order in &orders.pet {
        match *order {
            PetOrder::Gear(id) => world.pet.gear = Some(id),
            PetOrder::Locate(_) => world.pet.gear = Some(gear::ENEMY_LOCATOR),
            _ => {}
        }
    }
    sent.extend(orders.pet.into_iter().map(pet_message));
    for item in orders.activate_items {
        sent.push(Message::MenuActionRequest(MenuActionRequest {
            menuItemId: item,
            actionType: MenuActionRequestActionType::ACTIVATE,
            sourceType: SourceType::ITEM_BAR,
        }));
    }
    // A rocket as the Unity client fires it: y negated, and the sum never a multiple of 3.
    if let Some(rocket) = orders.rocket {
        let y = -rocket.y;
        let y = if (rocket.x + y) % 3 == 0 { y + 1 } else { y };
        sent.push(Message::AttackRocketRequest(AttackRocketRequest {
            targetId: rocket.target,
            targetX: rocket.x,
            targetY: y,
        }));
    }
    sent.extend(orders.cbs.iter().map(|o| o.message()));
    if let Some(fire) = orders.fire {
        let x = if fire.x % 3 == 0 { fire.x + 1 } else { fire.x };
        sent.push(Message::AttackLaserRequest(AttackLaserRequest {
            targetId: fire.target,
            targetX: x,
            targetY: 0,
        }));
    }
    sent
}

/// The messages a dispatch order comes to; the retrievers' list again after an instant one.
fn dispatch_messages(order: DispatchOrder) -> Vec<Message> {
    let list = || {
        Message::DispatchGetRetrieverListRequest(DispatchGetRetrieverListRequest {
            statusType: DispatchGetRetrieverListCommandStatusType::IN_PROGRESS,
        })
    };
    match order {
        DispatchOrder::List => vec![list()],
        DispatchOrder::Hire(id) => vec![Message::DispatchSendRetrieverRequest(
            DispatchSendRetrieverRequest {
                dispatchId: i32::from(id),
            },
        )],
        DispatchOrder::Collect(slot) => vec![Message::DispatchCollectRetrieverRequest(
            DispatchCollectRetrieverRequest { slotId: slot },
        )],
        DispatchOrder::Instant(slot) => vec![
            Message::DispatchInstantCompleteRequest(DispatchInstantCompleteRequest {
                slotId: slot,
            }),
            list(),
        ],
    }
}

/// A window shown as on a Unity server: its frame shown, then its button pressed.
fn window_shown(window: &str) -> [Message; 2] {
    [
        Message::UIWindowUpdateRequest(UIWindowUpdateRequest {
            itemId: window.into(),
            height: 200,
            width: 200,
            posX: 0,
            posY: 0,
            maximized: true,
        }),
        requests::button(window),
    ]
}

/// The message an assembly order comes to.
fn assembly_message(order: AssemblyOrder) -> Message {
    match order {
        AssemblyOrder::Open => Message::SynthesisInventoryRequest(SynthesisInventoryRequest {}),
        AssemblyOrder::Build { recipe, amount } => {
            Message::AssemblyBuildRequest(AssemblyBuildRequest {
                recipeLootId: recipe,
                amount,
                targetItemId: 0,
            })
        }
        AssemblyOrder::Collect(recipe) => Message::AssemblyCollectRequest(AssemblyCollectRequest {
            targetItemId: 0,
            recipeLootId: recipe,
        }),
        // The amount of an upgrade is the item's upgrade level after it (a new item is 0), not
        // how many levels it goes up: the server refuses one below the item's level.
        AssemblyOrder::Upgrade { recipe, item, to } => {
            Message::AssemblyBuildRequest(AssemblyBuildRequest {
                recipeLootId: recipe,
                amount: i64::from(to - 1),
                targetItemId: item,
            })
        }
        AssemblyOrder::CollectUpgrades(keys) => {
            Message::AssemblyCollectAllRequest(AssemblyCollectAllRequest {
                allRequests: (keys.into_iter())
                    .map(|(recipe, item)| {
                        Some(Box::new(AssemblyCollectRequest {
                            targetItemId: item,
                            recipeLootId: recipe,
                        }))
                    })
                    .collect(),
            })
        }
    }
}

/// The message a hangar order comes to.
fn equip_message(order: EquipOrder) -> Message {
    use crate::game::behaviours::auto_loadout::Move;
    tracing::debug!("equip order: {order:?}");
    match order {
        EquipOrder::List => Message::HangarListRequest(HangarListRequest {}),
        EquipOrder::Fetch(ship) => {
            Message::HangarShipEquipmentRequest(HangarShipEquipmentRequest { shipId: ship })
        }
        EquipOrder::Move(Move {
            config,
            hangar,
            on,
            drone,
            row,
            equip,
            items,
        }) => Message::HangarShipMoveItemsRequest(HangarShipMoveItemsRequest {
            slotSet: row.into(),
            droneId: drone,
            source: if equip { "inventory" } else { on }.into(),
            hangarId: hangar as i32,
            destination: if equip { on } else { "inventory" }.into(),
            items,
            index: 0,
            configId: config,
        }),
        EquipOrder::Clear { config, ship } => {
            Message::HangarShipClearConfigRequest(HangarShipClearConfigRequest {
                wipe: 0,
                configId: config,
                shipId: ship,
            })
        }
        EquipOrder::Load(ship) => {
            Message::HangarShipLoadConfigRequest(HangarShipLoadConfigRequest { shipId: ship })
        }
        EquipOrder::Save(ship) => {
            Message::HangarShipSaveConfigRequest(HangarShipSaveConfigRequest { shipId: ship })
        }
        EquipOrder::Activate(ship) => {
            Message::HangarShipActivateShipRequest(HangarShipActivateShipRequest { shipId: ship })
        }
        EquipOrder::RepairModule(item) => Message::HangarShipRepairModuleRequest(
            orbiter_protocol::HangarShipRepairModuleRequest { itemId: item },
        ),
        EquipOrder::CpuAmmo { item, ammo } => Message::HangarShipAutoBuyCpuAmmoRequest(
            orbiter_protocol::HangarShipAutoBuyCpuAmmoRequest {
                itemId: item,
                ammoLootId: ammo,
            },
        ),
        EquipOrder::SellDrone(drone) => {
            Message::HangarShipSellDroneRequest(orbiter_protocol::HangarShipSellDroneRequest {
                droneId: drone.into(),
            })
        }
    }
}

/// The message an auction order comes to.
fn auction_message(order: AuctionOrder) -> Message {
    match order {
        AuctionOrder::List => Message::AuctionListRequest(AuctionListRequest {
            auctionType: String::new(),
        }),
        AuctionOrder::Bid { loot, kind, price } => Message::AuctionBidRequest(AuctionBidRequest {
            lootId: loot,
            price,
            r#type: kind,
        }),
    }
}

/// The message a gate dispatch order comes to.
fn gate_message(order: GateOrder) -> Message {
    match order {
        GateOrder::List => Message::DispatchGetGateListRequest(DispatchGetGateListRequest {}),
        GateOrder::Send(id) => {
            Message::DispatchSendGateRequest(DispatchSendGateRequest { gateId: id })
        }
        GateOrder::Collect(id) => {
            Message::DispatchCollectGateRewardRequest(DispatchCollectGateRewardRequest {
                gateId: id,
            })
        }
    }
}

/// The message a Trinity Trials order comes to.
fn trinity_message(order: TrinityOrder) -> Message {
    match order {
        TrinityOrder::Info(kind) => {
            Message::TrinityTrialsUIRequest(TrinityTrialsUIRequest { optionalType: kind })
        }
        TrinityOrder::Upgrade { cost, amount } => {
            Message::TrinityTrialsDropLevelOptionalRequest(TrinityTrialsDropLevelOptionalRequest {
                costLootId: cost,
                costLootAmount: amount,
            })
        }
        TrinityOrder::Claim { vip } => {
            Message::TrinityTrialsClaimPassRewardRequest(TrinityTrialsClaimPassRewardRequest {
                isVip: vip,
                rewardLevel: 0,
            })
        }
        TrinityOrder::Enter {
            attribute,
            difficulty,
        } => Message::TrinityTrialsGateEnterRequest(TrinityTrialsGateEnterRequest {
            attributeType: attribute,
            difficulty,
        }),
    }
}

/// The message a P.E.T. order comes to, as the client's P.E.T. window asks. A launch says
/// launch, not toggle: a toggle sent while the server already has it out (the last launch not
/// shown yet) would call it back in.
fn pet_message(order: PetOrder) -> Message {
    match order {
        PetOrder::Gear(gear) => Message::PetGearActivationRequest(PetGearActivationRequest {
            gearTypeToActivate: PetGearType::from_i16(gear)
                .ok()
                .map(|gear| Box::new(PetGearTypeModule { typeValue: gear })),
            optParam: 0,
        }),
        PetOrder::Locate(npc) => Message::PetGearActivationRequest(PetGearActivationRequest {
            gearTypeToActivate: Some(Box::new(PetGearTypeModule {
                typeValue: PetGearType::ENEMY_LOCATOR,
            })),
            optParam: npc,
        }),
        other => Message::PetRequest(PetRequest {
            petRequestType: match other {
                PetOrder::Launch => PetRequestType::LAUNCH,
                PetOrder::PutAway => PetRequestType::DEACTIVATE,
                PetOrder::Repair => PetRequestType::REPAIR_DESTROYED_PET,
                _ => PetRequestType::HOTKEY_BUY_FUEL,
            },
        }),
    }
}

/// The message a galaxy gate builder order comes to.
fn gg_message(order: GgOrder) -> Message {
    match order {
        GgOrder::Info => Message::GalaxyGateBuilderInfoRequest(GalaxyGateBuilderInfoRequest {}),
        GgOrder::Spin {
            gate,
            amount,
            multiplier,
        } => Message::GalaxyGateBuilderMultiEnergyRequest(GalaxyGateBuilderMultiEnergyRequest {
            gateId: gate,
            spinAmount: i8::try_from(amount).unwrap_or(1),
            useMultiplier: multiplier,
        }),
        GgOrder::Place(gate) => {
            Message::GalaxyGateBuilderSetupGateRequest(GalaxyGateBuilderSetupGateRequest {
                gateId: gate,
            })
        }
    }
}

/// The message a N.O.V.A. order comes to.
fn nova_message(order: NovaOrder) -> Message {
    let (command, id) = match order {
        NovaOrder::Roster => ("getRosterList", 0),
        NovaOrder::Toggle(id) => ("updateActiveCaptain", id),
    };
    Message::CaptainActionRequest(CaptainActionRequest {
        command: command.into(),
        captainId: id,
        perkId: 0,
        upgradeLevel: 0,
    })
}

/// The message a Voyager's Ascent order comes to.
fn voyagers_message(order: VoyagersOrder) -> Message {
    match order {
        VoyagersOrder::Info => Message::VoyagersUIRequest(VoyagersUIRequest {}),
        VoyagersOrder::Enter { level, free } => {
            Message::VoyagersGateEnterRequest(VoyagersGateEnterRequest {
                instanceLevel: level,
                isFree: free,
            })
        }
    }
}

/// The message a Fiesta Gate order comes to.
fn fiesta_message(order: FiestaOrder) -> Message {
    match order {
        FiestaOrder::Info => {
            Message::Birthday2025PointRewardRequest(Birthday2025PointRewardRequest {
                openWindow: true,
            })
        }
        // Level 0: every level reached.
        FiestaOrder::Claim => {
            Message::Birthday2025ClaimRequest(Birthday2025ClaimRequest { rewardLevel: 0 })
        }
        FiestaOrder::Open(portal) => requests::asset(portal),
        FiestaOrder::Enter(tier) => {
            Message::Birthday2025GateEnterRequest(Birthday2025GateEnterRequest {
                level: crate::game::world::FiestaWindow::wire_level(tier),
            })
        }
    }
}

/// The message a clan order comes to.
fn clan_message(order: ClanOrder) -> Message {
    match order {
        ClanOrder::Record => crate::game::clan::record(),
        ClanOrder::Payout {
            user_id,
            amount,
            reason,
        } => crate::game::clan::payout(user_id, amount, reason),
    }
}

/// The messages a Skylab order comes to, noted as asked at `now`: the Skylab window waits on
/// the answers.
fn skylab_messages(order: SkylabOrder, skylab: &mut Skylab, now: Ms) -> Vec<Message> {
    use orbiter_protocol::{SkylabPurchaseRobotRequest, SkylabViewModuleRequest};
    let view = |skylab: &mut Skylab, module: &str| {
        skylab.views_asked.insert(module.into(), now);
        Message::SkylabViewModuleRequest(SkylabViewModuleRequest {
            moduleName: module.into(),
        })
    };
    match order {
        SkylabOrder::Refresh => {
            skylab.main_asked = Some(now);
            vec![requests::skylab("", "", 0, 0)]
        }
        SkylabOrder::Upgrade(construction) => {
            skylab.upgrade_asked = Some((construction.into(), now));
            vec![requests::skylab(construction, "upgrade", 0, 0)]
        }
        SkylabOrder::View(module) => vec![view(skylab, module)],
        SkylabOrder::BuyRobot { construction, tier } => {
            skylab.robot_bought_for = Some(construction.into());
            vec![Message::SkylabPurchaseRobotRequest(
                SkylabPurchaseRobotRequest {
                    construction: construction.into(),
                    robotType: tier,
                },
            )]
        }
        // As the game's own Send: the transport module's page opened, then the transport from
        // it in the free mode (none named).
        SkylabOrder::Transport { promerium, seprom } => {
            let page = view(skylab, TRANSPORT_MODULE);
            skylab.transport_asked = Some(now);
            vec![
                page,
                requests::skylab(TRANSPORT_MODULE, "startTransport", promerium, seprom),
            ]
        }
    }
}

/// The messages a lab order comes to: the lab asked for, a slot topped up, or both.
fn lab_messages(order: LabOrder) -> Vec<Message> {
    let mut sent = Vec::new();
    match order {
        LabOrder::Ask => sent.push(Message::LabUpdateRequest(LabUpdateRequest {})),
        order @ (LabOrder::TopUp { slot, ore, units }
        | LabOrder::AskAndTopUp { slot, ore, units }) => {
            if matches!(order, LabOrder::AskAndTopUp { .. }) {
                sent.push(Message::LabUpdateRequest(LabUpdateRequest {}));
            }
            if let (Ok(item), Ok(ore)) = (
                LabItem::from_i16(i16::try_from(slot).unwrap_or(-1)),
                OreType::from_i16(i16::try_from(ore).unwrap_or(-1)),
            ) {
                sent.push(Message::LabUpdateItemRequest(LabUpdateItemRequest {
                    itemToUpdate: Some(Box::new(LabItemModule { itemValue: item })),
                    updateWith: Some(Box::new(OreCountModule {
                        oreType: Some(Box::new(OreTypeModule { typeValue: ore })),
                        count: units,
                    })),
                }));
            }
        }
    }
    sent
}

/// The message a group order comes to.
pub fn group_message(order: GroupOrder) -> Message {
    match order {
        GroupOrder::ToggleBlock => {
            Message::GroupInvitationBlockToggleRequest(GroupInvitationBlockToggleRequest {})
        }
        GroupOrder::Open(open) => Message::InvitationModeRequest(InvitationModeRequest {
            mode: Some(Box::new(InvitationModeModule {
                mode: if open {
                    InvitationMode::FREE_FOR_ALL
                } else {
                    InvitationMode::BOSS_ONLY
                },
            })),
        }),
        GroupOrder::Accept(id) => {
            Message::InvitationAcceptRequest(InvitationAcceptRequest { inviterId: id })
        }
        GroupOrder::InviteName(name) => {
            Message::InvitationCreationRequest(InvitationCreationRequest { name })
        }
        GroupOrder::InviteId(id) => {
            Message::GroupInvitationRequest(GroupInvitationRequest { candidateId: id })
        }
        GroupOrder::Leave => Message::LeaveGroupRequest(LeaveGroupRequest {}),
        GroupOrder::Kick(id) => Message::KickMemberRequest(KickMemberRequest { memberId: id }),
        GroupOrder::Lead(id) => Message::ChangeLeaderRequest(ChangeLeaderRequest { memberId: id }),
        GroupOrder::Decline(id) => {
            Message::InvitationRejectRequest(InvitationRejectRequest { inviterId: id })
        }
    }
}

#[cfg(test)]
mod equip_message_tests {
    use super::*;

    #[test]
    fn a_buy_cpus_ammo_goes_as_the_hangars_auto_buy_request() {
        let order = EquipOrder::CpuAmmo {
            item: 42,
            ammo: "ammunition_laser_ucb-100".into(),
        };
        assert_eq!(
            equip_message(order),
            Message::HangarShipAutoBuyCpuAmmoRequest(
                orbiter_protocol::HangarShipAutoBuyCpuAmmoRequest {
                    itemId: 42,
                    ammoLootId: "ammunition_laser_ucb-100".into(),
                }
            )
        );
    }
}

#[cfg(test)]
mod assembly_message_tests {
    use super::*;

    #[test]
    fn an_upgrade_asks_for_the_level_after_it_not_the_levels_up() {
        // An L4 copy (upgrade level 3) to L5 asks for upgrade level 4.
        let order = AssemblyOrder::Upgrade {
            recipe: "upgrade_upgrade-class2".into(),
            item: 89,
            to: 5,
        };
        assert_eq!(
            assembly_message(order),
            Message::AssemblyBuildRequest(AssemblyBuildRequest {
                recipeLootId: "upgrade_upgrade-class2".into(),
                amount: 4,
                targetItemId: 89,
            })
        );
    }
}

#[cfg(test)]
mod pet_message_tests {
    use super::*;

    #[test]
    fn a_launch_asks_to_launch_not_to_toggle() {
        let request = |kind| {
            Message::PetRequest(PetRequest {
                petRequestType: kind,
            })
        };
        assert_eq!(
            pet_message(PetOrder::Launch),
            request(PetRequestType::LAUNCH)
        );
        assert_eq!(
            pet_message(PetOrder::PutAway),
            request(PetRequestType::DEACTIVATE)
        );
    }
}
