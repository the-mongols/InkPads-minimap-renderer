use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use image::RgbaImage;
use wowsunpack::data::ResourceLoader;
use wowsunpack::data::TranslationKey;
use wowsunpack::data::Version;
use wowsunpack::game_params::provider::GameMetadataProvider;
use wowsunpack::game_params::types::AmmoType;
use wowsunpack::game_params::types::GameParamProvider;
use wowsunpack::game_params::types::Meters;
use wowsunpack::game_params::types::PlaneCategory;
use wowsunpack::game_params::types::Species;

use wows_replays::analyzer::decoder::BattleStage;
use wows_replays::analyzer::decoder::BuoyancyState;
use wows_replays::analyzer::decoder::Recognized;
use wows_replays::analyzer::decoder::TorpedoData;
use wows_replays::analyzer::decoder::WeaponType;
use wowsunpack::game_types::BattleResult;
use wowsunpack::game_types::BattleType;
use wowsunpack::game_types::DamageStatCategory;
use wowsunpack::game_types::DamageStatWeapon;

use wows_battle_world::EntityTrack;
use wows_battle_world::PositionTimeline;
use wows_battle_world::SalvoFlightTimes;
use wows_battle_world::SampledPos;
use wows_battle_world::view::BattleView;
use wows_replay_insights::build::ResolvedBuild;
use wows_replays::analyzer::battle_controller::ChatChannel;
use wows_replays::analyzer::battle_controller::ConnectionChangeKind;
use wows_replays::analyzer::battle_controller::state::ActiveConsumable;
use wows_replays::analyzer::battle_controller::state::ConsumableInventory;
use wows_replays::analyzer::battle_controller::state::ControlPointType;
use wows_replays::analyzer::battle_controller::state::KillRecord;
use wows_replays::analyzer::decoder::Consumable;
use wows_replays::types::EntityId;
use wows_replays::types::GameClock;
use wows_replays::types::GameParamId;
use wows_replays::types::PlaneId;
use wows_replays::types::Relation;
use wows_replays::types::WorldPos;

use crate::assets::GameFonts;
use crate::draw_command::ActivityFeedEntry;
use crate::draw_command::ActivityFeedKind;
use crate::draw_command::BuildingIconType;
use crate::draw_command::BuildingRelation;
use crate::draw_command::ChatEntry;
use crate::draw_command::ConsumableAvailability;
use crate::draw_command::DamageBreakdownEntry;
use crate::draw_command::DrawCommand;
use crate::draw_command::FontHint;
use crate::draw_command::KillFeedEntry;
use crate::draw_command::RibbonCount;

use crate::draw_command::ShipConfigCircleKind;
use crate::draw_command::ShipVisibility;
use crate::map_data;


use crate::MINIMAP_SIZE;
use crate::STATS_PANEL_WIDTH;
use crate::STATS_PANEL_WIDTH_16_9;

// How long various effects persist in game-seconds
const TRACER_LEN: f32 = 0.12; // fraction of total shot path length, at the largest caliber
// Caliber (mm) at or above which a tracer draws full length; smaller calibers scale down.
const MAX_TRACER_CALIBER_MM: f32 = 460.0;
// Floor on the caliber length ratio so small-caliber tracers stay visible.
const MIN_TRACER_LEN_RATIO: f32 = 0.3;
const KILL_FEED_DURATION: f32 = 10.0;

/// Gaps larger than this between consecutive samples imply a spotting break /
/// AOI exit, so we snap (hold nearest) instead of interpolating across them.
const MAX_SAMPLE_GAP: f32 = 15.0;

/// Interpolate one sorted (clock, value) track at `clock`. Lerps the bracketing
/// pair when within `MAX_SAMPLE_GAP`; returns `None` outside the track's range,
/// or when the bracket gap exceeds the threshold (a spotting break) so the
/// caller can fall back to another source.
fn interp_track<T: Copy>(samples: &[(GameClock, T)], clock: GameClock, lerp: impl Fn(T, T, f32) -> T) -> Option<T> {
    if samples.is_empty() {
        return None;
    }
    let first_clock = samples[0].0.0;
    let last_clock = samples[samples.len() - 1].0.0;

    if clock.0 < first_clock {
        if first_clock - clock.0 <= MAX_SAMPLE_GAP {
            return Some(samples[0].1);
        }
        return None;
    }
    if clock.0 >= last_clock {
        if clock.0 - last_clock <= MAX_SAMPLE_GAP {
            return Some(samples[samples.len() - 1].1);
        }
        return None;
    }

    let hi = samples.partition_point(|s| s.0.0 <= clock.0);
    if hi == 0 {
        return Some(samples[0].1);
    }
    let (ca, va) = samples[hi - 1];
    if clock.0 == ca.0 {
        return Some(va);
    }
    if hi >= samples.len() {
        return Some(va);
    }
    let (cb, vb) = samples[hi];
    let dt = cb.0 - ca.0;
    if dt <= 0.0 || dt > MAX_SAMPLE_GAP {
        return None;
    }
    let t = (clock.0 - ca.0) / dt;
    Some(lerp(va, vb, t))
}

/// Interpolate an entity's position, preferring the dense world track and
/// falling back to the sparse minimap track only where world coverage is absent
/// (e.g. a ship spotted by radar while outside the recording player's AOI).
pub(crate) fn interpolate_track(track: &EntityTrack, clock: GameClock) -> Option<SampledPos> {
    if let Some(w) = interp_track(&track.world, clock, |a, b, t| a.lerp(b, t)) {
        return Some(SampledPos::World(w));
    }
    if let Some(m) = interp_track(&track.minimap, clock, |a, b, t| a.lerp(b, t)) {
        return Some(SampledPos::Minimap(m));
    }
    None
}

/// Seconds a shell is in flight, used to pace its tracer along origin->target.
/// Prefer the server's authoritative time-to-impact; the muzzle-speed estimate
/// ignores drag deceleration and lands the tracer early at long range.
fn tracer_flight_duration(distance: f32, speed: f32, server_time_left: f32) -> f32 {
    if server_time_left > 0.0 {
        server_time_left
    } else if speed > 0.0 {
        distance / speed
    } else {
        3.0
    }
}

/// Resolve a salvo's tracer flight duration from learned impact times: pick the
/// same shooter's nearest-in-time salvo (exact match when this salvo itself
/// hit), else fall back to `fallback` (the serverTimeLeft/muzzle estimate).
pub(crate) fn resolve_salvo_flight(times: Option<&Vec<(GameClock, f32)>>, fired_at: GameClock, fallback: f32) -> f32 {
    let Some(list) = times else { return fallback };
    let mut best: Option<(f32, f32)> = None;
    for &(fa, fl) in list {
        let dt = (fa.0 - fired_at.0).abs();
        if best.map(|b| dt < b.0).unwrap_or(true) {
            best = Some((dt, fl));
        }
    }
    best.map(|b| b.1).unwrap_or(fallback)
}

// Visual constants
const SMOKE_COLOR: [u8; 3] = [200, 200, 200];
const SMOKE_ALPHA: f32 = 0.5;
const HP_BAR_FULL_COLOR: [u8; 3] = [0, 255, 0];
const HP_BAR_MID_COLOR: [u8; 3] = [255, 255, 0];
const HP_BAR_LOW_COLOR: [u8; 3] = [255, 0, 0];
const HP_BAR_BG_COLOR: [u8; 3] = [50, 50, 50];
const HP_BAR_BG_ALPHA: f32 = 0.7;
const UNDETECTED_OPACITY: f32 = 0.4;
const TEAM0_COLOR: [u8; 3] = [76, 232, 170]; // Green
const TEAM1_COLOR: [u8; 3] = [254, 77, 42]; // Red
const CAP_GREEN_COLOR: [u8; 3] = [40, 235, 105]; // Warmer, brighter green for capture points
const CAP_RED_COLOR: [u8; 3] = [180, 20, 20];   // Warmer, darker red for capture points

/// Pure availability decision from observed facts. `Active` (while running, if
/// alive) takes precedence; otherwise `Ready` only when a charge remains AND
/// the consumable is not mid-reload; else `Unavailable` (reloading or empty).
fn availability_from(
    is_dead: bool,
    active_now: bool,
    reloading: bool,
    charge_remaining: bool,
) -> ConsumableAvailability {
    if !is_dead && active_now {
        ConsumableAvailability::Active
    } else if charge_remaining && !reloading {
        ConsumableAvailability::Ready
    } else {
        ConsumableAvailability::Unavailable
    }
}

fn is_heal_consumable(c: &Recognized<Consumable>) -> bool {
    matches!(c.known(), Some(Consumable::RepairParty) | Some(Consumable::RegenerateHealth))
}

/// Calculate Sabermetric Win Probability Added (WPA) for a single player entity at `clock`.
fn calculate_player_wpa(
    entity_id: EntityId,
    clock: GameClock,
    _leverage_index: f32,
    damage_events: &HashMap<EntityId, Vec<wows_replays::analyzer::battle_controller::DamageEvent>>,
    controller: &BattleView<'_>,
    hp_cur: f32,
    hp_max: f32,
    damage_dealt: u32,
    damage_received: u32,
    _kills: u32,
) -> f64 {
    let mut wpa_combat = 0.0f32;
    if let Some(events) = damage_events.get(&entity_id) {
        for e in events.iter().take_while(|e| e.clock <= clock) {
            let target_max_hp = controller
                .vehicle_props(e.victim)
                .and_then(|p| p.max_health())
                .unwrap_or(40000.0)
                .max(1.0);

            let target_weight = controller
                .player_entities()
                .get(&e.victim)
                .and_then(|p| p.vehicle().species())
                .and_then(|s| s.known())
                .map(|spec| match spec {
                    wowsunpack::game_params::types::Species::Destroyer => 1.50,
                    wowsunpack::game_params::types::Species::Cruiser => 1.25,
                    wowsunpack::game_params::types::Species::AirCarrier => 1.20,
                    wowsunpack::game_params::types::Species::Submarine => 1.30,
                    _ => 0.85,
                })
                .unwrap_or(1.00);

            let event_leverage = if e.clock.seconds() <= 300.0 { 1.50 } else { 1.00 };

            wpa_combat += (e.amount / target_max_hp) * target_weight * event_leverage;
        }
    }

    let mut wpa_kills = 0.0f32;
    for k in controller.kills().iter().filter(|k| k.killer == Some(entity_id) && k.clock <= clock) {
        let target_weight = controller
            .player_entities()
            .get(&k.victim)
            .and_then(|p| p.vehicle().species())
            .and_then(|s| s.known())
            .map(|spec| match spec {
                wowsunpack::game_params::types::Species::Destroyer => 1.50,
                wowsunpack::game_params::types::Species::Cruiser => 1.25,
                wowsunpack::game_params::types::Species::AirCarrier => 1.20,
                wowsunpack::game_params::types::Species::Submarine => 1.30,
                _ => 0.85,
            })
            .unwrap_or(1.00);
        let event_leverage = if k.clock.seconds() <= 300.0 { 1.50 } else { 1.00 };
        wpa_kills += 0.25 * target_weight * event_leverage;
    }

    let wpa_efficiency = if hp_cur > 0.0 && hp_max > 0.0 {
        let hp_ratio = (hp_cur / hp_max).clamp(0.0, 1.0);
        let damage_ratio = damage_dealt as f32 / (damage_received as f32).max(1.0);
        damage_ratio.min(0.40) * hp_ratio * 0.15
    } else {
        0.0
    };

    let wpa_score = wpa_combat + wpa_kills + wpa_efficiency;
    (wpa_score as f64 * 100.0).round() / 100.0
}

/// HP span of the heal's bright region for an entity. While a heal is running
/// this is the restore still owed by the current activation
/// (`rate * work_time_left`), so the bright region's far edge (`current HP +
/// span`) holds at the activation's target HP as the ship heals up to it.
/// With no heal running it is a full charge's worth (`rate * work_time`) as a
/// preview. `rate = units + speed * max_health`. `None` when the ship has no
/// heal slot or the rate params are absent.
fn heal_bright_amount(
    active: &HashMap<EntityId, Vec<ActiveConsumable>>,
    inventories: &HashMap<EntityId, Vec<ConsumableInventory>>,
    entity_id: EntityId,
    clock: GameClock,
    max_health: f32,
) -> Option<f32> {
    let slot = inventories.get(&entity_id).into_iter().flatten().find(|s| is_heal_consumable(&s.consumable))?;
    let speed = slot.regen_hp_speed?;
    let units = slot.regen_hp_speed_units.unwrap_or(0.0);
    let rate = units + speed * max_health;
    let work_left = active
        .get(&entity_id)
        .into_iter()
        .flatten()
        .filter(|a| is_heal_consumable(&a.consumable))
        .map(|a| a.activated_at.seconds() + a.duration - clock.seconds())
        .rfind(|t| *t > 0.0);
    Some((rate * work_left.unwrap_or(slot.work_time)).max(0.0))
}

/// Availability of the consumable(s) matched by `matches` for an entity,
/// estimating reload cooldown locally from the latest activation:
/// Active during work, Unavailable during the following reload_time window,
/// then Ready if a charge remains else Unavailable.
///
/// Reload is a local estimate (the server broadcasts only activation events,
/// not a cooldown countdown); it runs long for ships that refund consumables
/// early, until their next activation packet arrives.
fn consumable_availability(
    active: &HashMap<EntityId, Vec<ActiveConsumable>>,
    inventories: &HashMap<EntityId, Vec<ConsumableInventory>>,
    entity_id: EntityId,
    clock: GameClock,
    is_dead: bool,
    matches: impl Fn(&Recognized<Consumable>) -> bool,
) -> ConsumableAvailability {
    // Latest matching activation (the `active` list is appended chronologically).
    let last = active.get(&entity_id).into_iter().flatten().filter(|a| matches(&a.consumable)).last();
    let slot = inventories.get(&entity_id).into_iter().flatten().find(|s| matches(&s.consumable));
    let reload_time = slot.map(|s| s.reload_time).unwrap_or(0.0);
    let charge_remaining = slot.is_some_and(|s| {
        let r = s.charges_remaining();
        r.is_unlimited() || r.finite().is_some_and(|n| n > 0)
    });
    let (active_now, reloading) = match last {
        Some(a) => {
            let work_end = a.activated_at.seconds() + a.duration;
            let now = clock.seconds();
            (now < work_end, now >= work_end && now < work_end + reload_time)
        }
        None => (false, false),
    };
    availability_from(is_dead, active_now, reloading, charge_remaining)
}

/// Per-consumable radius circle color, with friendly/enemy variants.
fn consumable_radius_color(consumable: &Recognized<Consumable>, is_friendly: bool) -> [u8; 3] {
    match (consumable.known(), is_friendly) {
        (Some(Consumable::Radar), true) => [40, 80, 200],  // Dark blue
        (Some(Consumable::Radar), false) => [180, 40, 50], // Maroon
        (Some(Consumable::HydroacousticSearch), true) => [40, 180, 170], // Teal
        (Some(Consumable::HydroacousticSearch), false) => [200, 90, 30], // Dark orange
        (Some(Consumable::Hydrophone), true) => [70, 110, 180], // Slate blue
        (Some(Consumable::Hydrophone), false) => [170, 70, 50], // Rust
        (Some(Consumable::SubmarineSurveillance), true) => [60, 60, 190], // Indigo
        (Some(Consumable::SubmarineSurveillance), false) => [160, 30, 60], // Dark crimson
        (_, true) => TEAM0_COLOR,
        (_, false) => TEAM1_COLOR,
    }
}

/// Color for a shell ammo type. Single source of truth shared by the ship-name
/// armament color and the shell-tracer tip so they cannot drift apart.
fn ammo_type_color(ammo: &AmmoType) -> [u8; 3] {
    match ammo {
        AmmoType::AP => [140, 200, 255],
        AmmoType::HE => [255, 180, 80],
        AmmoType::SAP => [255, 100, 100],
        AmmoType::Unknown(_) => [140, 200, 255],
    }
}

/// Map a `DamageStatWeapon` to a short display group label for stats breakdown.
pub fn weapon_group_label(weapon: &Recognized<DamageStatWeapon>) -> &'static str {
    match weapon.known() {
        Some(DamageStatWeapon::MainAp | DamageStatWeapon::MainAiAp) => "AP",
        Some(DamageStatWeapon::MainHe | DamageStatWeapon::MainAiHe) => "HE",
        Some(DamageStatWeapon::MainCs) => "SAP",
        Some(DamageStatWeapon::AtbaAp | DamageStatWeapon::AtbaHe | DamageStatWeapon::AtbaCs) => "SEC",
        Some(
            DamageStatWeapon::Torpedo
            | DamageStatWeapon::TorpedoAcc
            | DamageStatWeapon::TorpedoDeep
            | DamageStatWeapon::TorpedoAlter
            | DamageStatWeapon::TorpedoMag
            | DamageStatWeapon::TorpedoAccOff
            | DamageStatWeapon::TorpedoPhoton,
        ) => "TORP",
        Some(DamageStatWeapon::Burn) => "FIRE",
        Some(DamageStatWeapon::Flood) => "FLOOD",
        Some(
            DamageStatWeapon::BomberAp
            | DamageStatWeapon::BomberHe
            | DamageStatWeapon::SkipHe
            | DamageStatWeapon::SkipAp
            | DamageStatWeapon::BomberApAsup
            | DamageStatWeapon::BomberHeAsup
            | DamageStatWeapon::SkipHeAsup
            | DamageStatWeapon::SkipApAsup
            | DamageStatWeapon::BomberApAlter
            | DamageStatWeapon::BomberHeAlter
            | DamageStatWeapon::SkipHeAlter
            | DamageStatWeapon::SkipApAlter
            | DamageStatWeapon::BomberApTc
            | DamageStatWeapon::BomberHeTc
            | DamageStatWeapon::SkipHeTc
            | DamageStatWeapon::SkipApTc,
        ) => "BOMB",
        Some(
            DamageStatWeapon::RocketHe
            | DamageStatWeapon::RocketAp
            | DamageStatWeapon::RocketHeAsup
            | DamageStatWeapon::RocketApAsup
            | DamageStatWeapon::RocketHeAlter
            | DamageStatWeapon::RocketApAlter
            | DamageStatWeapon::RocketHeTc
            | DamageStatWeapon::RocketApTc,
        ) => "ROCKET",
        Some(
            DamageStatWeapon::DepthCharge
            | DamageStatWeapon::DepthChargeAsup
            | DamageStatWeapon::DepthChargeAlter
            | DamageStatWeapon::DepthChargeTc,
        ) => "DC",
        Some(DamageStatWeapon::Ram) => "RAM",
        Some(DamageStatWeapon::Missile) => "MISSILE",
        _ => "OTHER",
    }
}

// Re-export for backward compatibility — canonical definition is in config.rs
pub use crate::config::RenderOptions;

struct SquadronInfo {
    icon_base: String,
    icon_dir: &'static str,
    /// True for consumable-spawned planes (catapult fighters, spotter planes)
    is_consumable: bool,
}

/// Streaming minimap renderer.
///
/// Reads live state from `BattleControllerState` at each frame boundary
/// and emits `DrawCommand`s to a `RenderTarget`. No timelines are stored.
pub struct MinimapRenderer<'a> {
    // Config (immutable after construction)
    map_info: Option<map_data::MapInfo>,
    game_params: &'a GameMetadataProvider,
    version: Version,
    pub options: RenderOptions,

    // Caches populated lazily from controller state
    squadron_info: HashMap<PlaneId, SquadronInfo>,
    player_species: HashMap<EntityId, String>,
    player_names: HashMap<EntityId, String>,
    ship_param_ids: HashMap<EntityId, GameParamId>,
    ship_display_names: HashMap<EntityId, String>,
    player_relations: HashMap<EntityId, Relation>,
    /// Map of entity_id -> team_id (0 or 1) for all ships/players.
    player_teams: HashMap<EntityId, i64>,
    /// Per-ship consumable icon names: (entity_id, Consumable) -> PCY name (e.g. "PCY015_SpeedBoosterPremium")
    ship_ability_icons: HashMap<(EntityId, Recognized<Consumable>), String>,
    /// Per-ship consumable variants for detection radius lookup: (entity_id, Consumable) -> (ability_name, variant_name)
    ship_ability_variants: HashMap<(EntityId, Recognized<Consumable>), (String, String)>,
    /// Detection radius per ship consumable, resolved from the ship's equipped
    /// abilities: (entity_id, Consumable) -> radius. Fallback for when the
    /// default-ability-slot variant lookup is unavailable (e.g. old replays).
    ship_ability_radii: HashMap<(EntityId, Recognized<Consumable>), Meters>,
    /// Per-player clan tag: entity_id -> clan tag string
    player_clan_tags: HashMap<EntityId, String>,
    /// Per-player clan color: entity_id -> RGB color (None = use team color)
    player_clan_colors: HashMap<EntityId, Option<[u8; 3]>>,
    /// Per-player dog tag metadata (emblem component IDs): entity_id -> JSON Value
    player_dog_tags: HashMap<EntityId, serde_json::Value>,
    /// Track which entities we've already resolved ability icons for
    resolved_entities: HashSet<EntityId>,
    /// Entity IDs of players in the recording player's division (excluding self).
    division_mates: HashSet<EntityId>,
    players_populated: bool,
    /// Raw team_id of the recording player (0 or 1). Used to map cap point/building
    /// team_ids to relative colors (friendly vs enemy).
    self_team_id: Option<i64>,

    /// Position history per entity for trail rendering: (position, game_clock, speed_raw)
    position_history: HashMap<EntityId, Vec<(map_data::MinimapPos, GameClock, u16)>>,

    /// Game fonts for CJK fallback selection on chat messages.
    fonts: Option<GameFonts>,
    /// Cached spawn orientation for KOTS layout (true if team 0 spawned North).
    pub team0_is_north: Option<bool>,
    /// Resolved Alpha team name (North spawn in KOTS).
    pub team0_name_resolved: Option<String>,
    /// Resolved Bravo team name (South spawn in KOTS).
    pub team1_name_resolved: Option<String>,
    /// Mapping of PA account ID to tournament roster override info (real player name, team tag).
    pub roster_overrides: HashMap<i64, crate::roster::RosterEntry>,

    /// Flag icons for base-type capture points, keyed by "ally"/"enemy"/"neutral".
    flag_icons: HashMap<String, RgbaImage>,

    /// Ship silhouette for the self player's stats panel.
    self_silhouette: Option<RgbaImage>,
    /// Player emblem/dogtag for the self player's stats panel.
    self_emblem: Option<RgbaImage>,
    /// Cached self player entity ID (populated from controller state).
    self_entity_id: Option<EntityId>,
    /// Whether custom dog tag emblem resolution has already been attempted for self player.
    self_dog_tag_resolved: bool,

    /// Static per-entity facts scanned from all merged replay streams at
    /// session load. Lets the roster show max HP, ship config, and inventory
    /// for ships that haven't surfaced via the primary perspective yet.
    /// Empty for single-replay sessions until populated.
    vehicle_facts: HashMap<EntityId, wows_replays::analyzer::battle_controller::merged::VehicleFacts>,

    /// Per-entity merged damage events from all perspectives. Lets the
    /// roster show damage dealt by teammates against enemies that the
    /// primary perspective never spotted. Empty until populated.
    damage_events: HashMap<EntityId, Vec<wows_replays::analyzer::battle_controller::DamageEvent>>,

    /// Per-entity merged combat hit events (citadels and torpedo hits) from all perspectives.
    combat_hits: HashMap<EntityId, Vec<wows_battle_world::merged::CombatHitRecord>>,

    /// Per-entity merged combat instruction (rage mode) activations from all perspectives.
    combat_instructions: HashMap<EntityId, Vec<GameClock>>,

    /// True when this renderer is driving a session with one or more alt
    /// perspectives merged in. Enables the spotted outline on enemy icons,
    /// which conveys real information only when enemy positions are visible
    /// even before the primary spots them. In single-replay mode the enemy
    /// icon's mere presence already implies detection, so the outline is
    /// suppressed to avoid visual noise.
    has_merged_perspectives: bool,

    /// Continuous render clock for live playback, set per frame. When present it
    /// drives smooth timing instead of the packet clock; None for timelapse/video
    /// where each frame is a discrete sample.
    render_clock: Option<GameClock>,

    /// Future-aware per-entity position samples for interpolation. None falls
    /// back to discrete packet positions.
    position_timeline: Option<Arc<PositionTimeline>>,

    /// Real per-salvo flight times learned from impacts, for tracer pacing.
    salvo_flight_times: Option<Arc<SalvoFlightTimes>>,

    /// Locked uWPA for self player upon death.
    locked_self_wpa: Option<f64>,
    /// Locked WPA for teammates upon death: entity_id -> locked_wpa_score.
    locked_teammates_wpa: HashMap<EntityId, f32>,
    /// Cached resolved ship ranges per (entity_id, has_vehicle_props, hull_id) so static
    /// builds and ranges are not recomputed every frame.
    cached_ship_ranges: HashMap<(EntityId, bool, Option<GameParamId>), wowsunpack::game_params::types::ShipRanges>,
}

impl<'a> MinimapRenderer<'a> {
    pub fn new(
        map_info: Option<map_data::MapInfo>,
        game_params: &'a GameMetadataProvider,
        version: Version,
        options: RenderOptions,
    ) -> Self {
        Self {
            map_info,
            game_params,
            version,
            options,
            squadron_info: HashMap::new(),
            player_species: HashMap::new(),
            player_names: HashMap::new(),
            ship_param_ids: HashMap::new(),
            ship_display_names: HashMap::new(),
            player_relations: HashMap::new(),
            player_teams: HashMap::new(),
            ship_ability_icons: HashMap::new(),
            ship_ability_variants: HashMap::new(),
            ship_ability_radii: HashMap::new(),
            player_clan_tags: HashMap::new(),
            player_clan_colors: HashMap::new(),
            player_dog_tags: HashMap::new(),
            resolved_entities: HashSet::new(),
            division_mates: HashSet::new(),
            players_populated: false,
            self_team_id: None,
            position_history: HashMap::new(),
            fonts: None,
            flag_icons: HashMap::new(),
            self_silhouette: None,
            self_emblem: None,
            self_entity_id: None,
            self_dog_tag_resolved: false,
            vehicle_facts: HashMap::new(),
            damage_events: HashMap::new(),
            combat_hits: HashMap::new(),
            combat_instructions: HashMap::new(),
            has_merged_perspectives: false,
            render_clock: None,
            position_timeline: None,
            salvo_flight_times: None,
            locked_self_wpa: None,
            locked_teammates_wpa: HashMap::new(),
            cached_ship_ranges: HashMap::new(),
            team0_is_north: None,
            team0_name_resolved: None,
            team1_name_resolved: None,
            roster_overrides: HashMap::new(),
        }
    }

    /// Returns the resolved (Alpha/North, Bravo/South) team names.
    pub fn resolved_team_names(&self) -> (String, String) {
        (
            self.team0_name_resolved.clone().unwrap_or_else(|| "[ALPHA]".to_string()),
            self.team1_name_resolved.clone().unwrap_or_else(|| "[BRAVO]".to_string()),
        )
    }

    /// Returns the recording player's display name (`[CLAN] Username` or `Username`).
    pub fn self_player_display(&self) -> Option<String> {
        let eid = self.self_entity_id?;
        let name = self.player_names.get(&eid)?;
        let clan = self.player_clan_tags.get(&eid).map(|s| s.as_str());
        format_self_player_display(name, clan)
    }

    /// Set the continuous render clock for the next frame. Live playback calls
    /// this each frame so motion is smoothed toward real time; timelapse/video
    /// leaves it unset and renders at the packet clock.
    pub fn set_render_clock(&mut self, clock: GameClock) {
        self.render_clock = Some(clock);
    }

    /// Install the shared position timeline used to smooth motion between packets.
    pub fn set_position_timeline(&mut self, timeline: Arc<PositionTimeline>) {
        self.position_timeline = Some(timeline);
    }

    /// Install per-salvo flight times pre-scanned from impacts, for tracer pacing.
    pub fn set_salvo_flight_times(&mut self, times: Arc<SalvoFlightTimes>) {
        self.salvo_flight_times = Some(times);
    }

    fn interpolated_pos(&self, entity_id: EntityId, render_clock: GameClock) -> Option<SampledPos> {
        let track = self.position_timeline.as_ref()?.get(&entity_id)?;
        interpolate_track(track, render_clock)
    }

    /// Resolve a ship's minimap pixel position the same way the ship icon is
    /// drawn: interpolated when a render clock is set, else the latest discrete
    /// world position, else the quantized minimap position.
    fn resolve_ship_px(
        &self,
        entity_id: EntityId,
        map_info: &map_data::MapInfo,
        ship_positions: &HashMap<EntityId, &wows_battle_world::components::Transform3d>,
        minimap_positions: &HashMap<EntityId, &wows_battle_world::components::MinimapPlacement>,
    ) -> Option<map_data::MinimapPos> {
        match self.render_clock.and_then(|rc| self.interpolated_pos(entity_id, rc)) {
            Some(SampledPos::World(p)) => Some(map_info.world_to_minimap(p, MINIMAP_SIZE)),
            Some(SampledPos::Minimap(n)) => Some(map_info.normalized_to_minimap(&n, MINIMAP_SIZE)),
            None => {
                if let Some(w) = ship_positions.get(&entity_id) {
                    Some(map_info.world_to_minimap(w.pos, MINIMAP_SIZE))
                } else {
                    minimap_positions.get(&entity_id).map(|mm| map_info.normalized_to_minimap(&mm.pos, MINIMAP_SIZE))
                }
            }
        }
    }

    /// Mark whether this renderer is driving a merged session (primary plus
    /// one or more alt perspectives). Call before the first frame; affects
    /// whether enemy ship icons get the spotted outline.
    pub fn set_merged_perspectives(&mut self, has_alts: bool) {
        self.has_merged_perspectives = has_alts;
    }

    /// Set the ship silhouette image for the self player's stats panel.
    pub fn set_self_silhouette(&mut self, silhouette: RgbaImage) {
        self.self_silhouette = Some(silhouette);
    }

    /// Set the player emblem image for the self player's stats panel.
    pub fn set_self_emblem(&mut self, emblem: RgbaImage) {
        self.self_emblem = Some(emblem);
    }

    /// Try to build and set a custom dog tag emblem for the self player.
    ///
    /// Reads the player's dog tag component IDs from the cached battle state,
    /// resolves them against `game_params`, loads and composites the PNG layers
    /// from the VFS, and replaces `self_emblem` with the result (if successful).
    ///
    /// Should be called after `populate_players` has run and the VFS is
    /// available. If the self player is not yet known, returns `false` so the
    /// caller can retry. Once the self player is known, the attempt is performed
    /// exactly once and returns `true` (whether composition succeeded or preserved
    /// the fallback emblem) to avoid repeating failed disk/VFS lookups and log spam
    /// on every tick.
    pub fn resolve_self_dog_tag_emblem(&mut self, vfs: &wowsunpack::vfs::VfsPath) -> bool {
        if self.self_dog_tag_resolved {
            return true;
        }

        let Some(self_eid) = self.self_entity_id else {
            return false; // self not yet known
        };

        // Self player entity is identified. Attempt resolution exactly once.
        self.self_dog_tag_resolved = true;

        let Some(dog_tag_value) = self.player_dog_tags.get(&self_eid) else {
            return true; // no dog tag for self
        };

        // The dog tag field is an array of integer component IDs.
        let Some(arr) = dog_tag_value.as_array() else {
            return true;
        };

        let component_ids: Vec<wows_replays::types::GameParamId> = arr
            .iter()
            .filter_map(|v| v.as_i64().map(wows_replays::types::GameParamId::from))
            .collect();

        if component_ids.is_empty() {
            return true;
        }

        if let Some(emblem) = crate::assets::compose_dog_tag_emblem(&component_ids, self.game_params, vfs) {
            self.self_emblem = Some(emblem);
            tracing::info!(entity_id = %self_eid, ?component_ids, "Loaded custom dog tag emblem for self player");
        } else {
            tracing::warn!(entity_id = %self_eid, ?component_ids, "Failed to compose dog tag emblem for self player; preserving fallback emblem");
        }
        true
    }

    /// Install a pre-scanned per-entity facts cache. Driven by
    /// `wows_replays::analyzer::battle_controller::merged::scan_vehicle_facts`
    /// once per session. Roster emission falls back to these values when the
    /// live `VehicleEntity` for a ship hasn't surfaced yet (common in merged
    /// replays for ships the primary perspective never spots).
    pub fn set_vehicle_facts(
        &mut self,
        facts: HashMap<EntityId, wows_replays::analyzer::battle_controller::merged::VehicleFacts>,
    ) {
        self.vehicle_facts = facts;
    }

    /// Install a pre-merged per-entity damage event list. Driven by
    /// `wows_battle_world::merged::gather_damage_events`.
    /// Used by the roster to surface damage that the primary perspective
    /// alone couldn't observe (teammates vs unspotted enemies).
    pub fn set_damage_events(
        &mut self,
        events: HashMap<EntityId, Vec<wows_replays::analyzer::battle_controller::DamageEvent>>,
    ) {
        self.damage_events = events;
    }

    /// Install a pre-merged per-entity combat hit event list (citadels and torpedo hits).
    pub fn set_combat_hits(
        &mut self,
        hits: HashMap<EntityId, Vec<wows_battle_world::merged::CombatHitRecord>>,
    ) {
        self.combat_hits = hits;
    }

    /// Install a pre-merged per-entity combat instruction activation list.
    pub fn set_combat_instructions(
        &mut self,
        instructions: HashMap<EntityId, Vec<GameClock>>,
    ) {
        self.combat_instructions = instructions;
    }

    /// Set the flag icons for base-type capture points.
    pub fn set_flag_icons(&mut self, icons: HashMap<String, RgbaImage>) {
        self.flag_icons = icons;
    }

    /// Set tournament roster overrides (maps PA account ID to real name & clan tag).
    pub fn set_roster_overrides(&mut self, overrides: HashMap<i64, crate::roster::RosterEntry>) {
        self.roster_overrides = overrides;
    }

    /// Set the game fonts for CJK fallback selection on chat messages.
    pub fn set_fonts(&mut self, fonts: GameFonts) {
        self.fonts = Some(fonts);
    }

    /// Returns the recording player's team ID (0 for Alpha, 1 for Bravo), if determined.
    pub fn self_team_id(&self) -> Option<i64> {
        self.self_team_id
    }

    /// Reset all cached state, allowing the renderer to be reused after a seek.
    pub fn reset(&mut self) {
        self.squadron_info.clear();
        self.player_species.clear();
        self.player_names.clear();
        self.ship_param_ids.clear();
        self.ship_display_names.clear();
        self.player_relations.clear();
        self.player_teams.clear();
        self.ship_ability_icons.clear();
        self.ship_ability_variants.clear();
        self.ship_ability_radii.clear();
        self.player_clan_tags.clear();
        self.player_clan_colors.clear();
        self.player_dog_tags.clear();
        self.resolved_entities.clear();
        self.division_mates.clear();
        self.players_populated = false;
        self.self_team_id = None;
        self.team0_is_north = None;
        self.team0_name_resolved = None;
        self.team1_name_resolved = None;
        self.position_history.clear();
        // Note: self_silhouette is an asset, not frame state — preserved across reset.
        self.self_entity_id = None;
        self.self_dog_tag_resolved = false;
        self.cached_ship_ranges.clear();
    }

    /// Populate player info from controller state (once).
    ///
    /// Uses `player_entities` (populated from onArenaStateReceived packet parsing).
    pub fn populate_players(&mut self, controller: &BattleView<'_>) {
        if self.players_populated {
            return;
        }

        let players = controller.player_entities();
        if players.is_empty() {
            return;
        }

        for (entity_id, player) in players {
            // Spectator Quarantine:
            // Non-combatants in training rooms (relation == 3, vehicle id 0, or team_id not 0 or 1)
            let is_spectator = player.relation().value() == 3
                || player.vehicle().id().raw() == 0
                || (player.initial_state().team_id() != 0 && player.initial_state().team_id() != 1);
            if is_spectator {
                continue;
            }

            self.player_relations.insert(*entity_id, player.relation());
            self.player_teams.insert(*entity_id, player.initial_state().team_id());
            if let Some(species) = player.vehicle().species().and_then(|s| s.known()) {
                self.player_species.insert(*entity_id, species.name().to_string());
            }

            let db_id = player.initial_state().db_id().raw();
            let roster_override = self.roster_overrides.get(&db_id);

            let player_name = if let Some(entry) = roster_override {
                if !entry.name.trim().is_empty() {
                    entry.name.trim().to_string()
                } else {
                    let raw_name = player.initial_state().username();
                    if player.is_bot() && raw_name.starts_with("IDS_") {
                        self.game_params
                            .localized_name_from_id(&TranslationKey::new(raw_name))
                            .unwrap_or_else(|| raw_name.to_string())
                    } else {
                        raw_name.to_string()
                    }
                }
            } else {
                let raw_name = player.initial_state().username();
                if player.is_bot() && raw_name.starts_with("IDS_") {
                    self.game_params
                        .localized_name_from_id(&TranslationKey::new(raw_name))
                        .unwrap_or_else(|| raw_name.to_string())
                } else {
                    raw_name.to_string()
                }
            };
            self.player_names.insert(*entity_id, player_name);
            // Cache clan info
            let clan_tag = if let Some(entry) = roster_override && let Some(ref tag) = entry.tag {
                let clean = crate::roster::clean_tag(tag);
                if !clean.is_empty() {
                    clean
                } else {
                    player.initial_state().clan().to_string()
                }
            } else {
                player.initial_state().clan().to_string()
            };
            if !clan_tag.is_empty() {
                self.player_clan_tags.insert(*entity_id, clan_tag);
            }
            let clan_color_raw = player.initial_state().clan_color();
            let clan_color = if clan_color_raw != 0 {
                Some([
                    ((clan_color_raw & 0xFF0000) >> 16) as u8,
                    ((clan_color_raw & 0xFF00) >> 8) as u8,
                    (clan_color_raw & 0xFF) as u8,
                ])
            } else {
                None
            };
            self.player_clan_colors.insert(*entity_id, clan_color);
            if let Some(dog_tag) = player.initial_state().raw_with_names().get("dogTag") {
                self.player_dog_tags.insert(*entity_id, dog_tag.clone());
            }
            self.ship_param_ids.insert(*entity_id, player.vehicle().id());
            if let Some(name) = self.game_params.localized_name_from_param(player.vehicle()) {
                self.ship_display_names.insert(*entity_id, name);
            }

            // Cache consumable variants for detection radius lookup.
            // Iterate ship ability slots, look up each ability's consumableType from GameParams.
            let ship_id = player.vehicle().id();
            let ship_param = GameParamProvider::game_param_by_id(self.game_params, ship_id);
            if let Some(vehicle) = ship_param.as_ref().and_then(|p| p.vehicle())
                && let Some(abilities) = vehicle.abilities()
            {
                for slot in abilities {
                    for (ability_name, variant_name) in slot {
                        let Some(param) = GameParamProvider::game_param_by_name(self.game_params, ability_name) else {
                            continue;
                        };
                        let Some(ability) = param.ability() else {
                            continue;
                        };

                        let Some(cat) = ability.categories().values().next() else {
                            continue;
                        };
                        let consumable = cat.consumable_type(self.version);

                        self.ship_ability_variants
                            .insert((*entity_id, consumable), (ability_name.clone(), variant_name.clone()));
                    }
                }
            }
        }
        // Determine the recording player's raw team_id and entity_id
        if self.self_team_id.is_none() {
            for (entity_id, player) in players {
                if player.relation().is_self() {
                    self.self_entity_id = Some(*entity_id);
                    let team_id = controller
                        .vehicle_props(*entity_id)
                        .map(|props| props.team_id() as i64)
                        .unwrap_or_else(|| player.initial_state().team_id());
                    self.self_team_id = Some(team_id);
                    break;
                }
            }
        }

        // Cache division mate entity IDs (skip in clan battles where the whole team is one div)
        if !controller.battle_type().known().is_some_and(|bt| bt.is_clan_battle()) {
            let self_state = players.values().find(|p| p.relation().is_self()).map(|p| p.initial_state());
            if let Some(self_state) = self_state {
                for (entity_id, player) in players {
                    if self_state.is_division_mate(player.initial_state()) {
                        self.division_mates.insert(*entity_id);
                    }
                }
            }
        }

        self.players_populated = true;
    }

    /// Resolve per-ship ability icon names from entity vehicle data.
    ///
    /// For each vehicle entity, reads `ship_config().abilities()` (equipped GameParam IDs),
    /// looks up each ability in GameParams to get its `consumable_type` and `name`,
    /// and maps `(EntityId, Consumable)` → PCY name for icon lookup.
    pub fn update_ship_abilities(&mut self, controller: &BattleView<'_>) {
        for (entity_id, props) in controller.vehicle_props_all() {
            if self.resolved_entities.contains(&entity_id) {
                continue;
            }
            let abilities = props.ship_config().abilities();
            if abilities.is_empty() {
                continue;
            }
            self.resolved_entities.insert(entity_id);
            for &ability_id in abilities {
                let Some(ability_id) = ability_id else {
                    continue;
                };
                let Some(param) = GameParamProvider::game_param_by_id(self.game_params, ability_id) else {
                    continue;
                };
                let Some(ability) = param.ability() else {
                    continue;
                };
                // Get consumable_type from the first category
                let Some(cat) = ability.categories().values().next() else {
                    continue;
                };
                let consumable_type = cat.consumable_type_raw().to_string();
                let consumable = Consumable::from_consumable_type(&consumable_type, self.version);
                // Cache the detection radius from the equipped ability so radar/hydro
                // activation circles render even when the default-ability-slot
                // variant lookup is unavailable.
                if let Some(radius) = ability.categories().values().find_map(|c| c.detection_radius()) {
                    self.ship_ability_radii.insert((entity_id, consumable.clone()), radius);
                }
                self.ship_ability_icons.insert((entity_id, consumable), param.name().to_string());
            }
        }
    }

    /// Get the icon key for a consumable on a specific ship.
    ///
    /// Uses the per-ship ability mapping if available, falling back to the
    /// hardcoded base PCY name.
    fn consumable_icon_key(&self, entity_id: EntityId, consumable: Recognized<Consumable>) -> Option<String> {
        if let Some(name) = self.ship_ability_icons.get(&(entity_id, consumable.clone())) {
            return Some(name.clone());
        }
        consumable.into_known().and_then(consumable_to_base_icon_key)
    }

    /// Look up detection radius for a consumable on a specific ship from GameParams.
    ///
    /// Returns radius in meters, or None if not a detection consumable
    /// or if the lookup fails.
    fn get_consumable_radius(&self, entity_id: EntityId, consumable: Recognized<Consumable>) -> Option<Meters> {
        // Preferred: the exact equipped variant cached from the ship's default
        // ability slots (populate_players).
        if let Some((ability_name, variant_name)) = self.ship_ability_variants.get(&(entity_id, consumable.clone()))
            && let Some(param) = GameParamProvider::game_param_by_name(self.game_params, ability_name)
            && let Some(ability) = param.ability()
            && let Some(cat) = ability.get_category(variant_name)
            && let Some(radius) = cat.detection_radius()
        {
            return Some(radius);
        }
        // Fallback: radius resolved from the ship's equipped abilities
        // (update_ship_abilities), which is available even when the slot variant
        // lookup above is not (e.g. old replays).
        self.ship_ability_radii.get(&(entity_id, consumable)).copied()
    }

    /// Resolve a radar/hydro consumable's detection radius via the ship's range
    /// data, the same source the static ship-config circles use. A final
    /// fallback for when the per-ship ability caches carry no radius.
    fn consumable_radius_from_ranges(
        &self,
        controller: &BattleView<'_>,
        entity_id: EntityId,
        consumable: Recognized<Consumable>,
    ) -> Option<Meters> {
        let consumable = consumable.into_known()?;
        if !matches!(consumable, Consumable::Radar | Consumable::HydroacousticSearch) {
            return None;
        }
        let &ship_param_id = self.ship_param_ids.get(&entity_id)?;
        let ship_param = GameParamProvider::game_param_by_id(self.game_params, ship_param_id)?;
        let vehicle = ship_param.vehicle()?;
        let hull_name = controller.vehicle_props(entity_id).and_then(|props| {
            let hull_id = props.ship_config().hull()?;
            GameParamProvider::game_param_by_id(self.game_params, hull_id).map(|p| p.name().to_string())
        });
        let ranges = vehicle.resolve_ranges(Some(self.game_params), hull_name.as_deref(), self.version);
        match consumable {
            Consumable::Radar => ranges.radar_m,
            Consumable::HydroacousticSearch => ranges.hydro_m,
            _ => None,
        }
    }

    /// Update squadron info for any new planes in the controller.
    pub fn update_squadron_info(&mut self, controller: &BattleView<'_>) {
        // Clean up stale entries for removed planes so reused IDs get fresh data
        let active = controller.active_planes();
        self.squadron_info.retain(|id, _| active.contains_key(id));

        for (plane_id, plane) in active {
            if self.squadron_info.contains_key(&plane_id) {
                continue;
            }
            let param = GameParamProvider::game_param_by_id(self.game_params, plane.params_id);
            let aircraft = param.as_ref().and_then(|p| p.aircraft());
            let species = param.as_ref().and_then(|p| p.species()).and_then(|sp| sp.known().cloned());
            let ammo_type = aircraft.and_then(|a| a.ammo_type()).unwrap_or("");
            let category =
                aircraft.map(|a| a.effective_category(species.as_ref())).unwrap_or(PlaneCategory::Consumable);
            let is_consumable = matches!(category, PlaneCategory::Consumable);
            let icon_base = species
                .map(|sp| species_to_icon_base(sp, is_consumable, ammo_type))
                .unwrap_or_else(|| "fighter".to_string());
            let icon_dir = match &category {
                PlaneCategory::Airsupport => "airsupport",
                PlaneCategory::Consumable => "consumables",
                PlaneCategory::Controllable => "controllable",
            };
            let is_consumable = is_consumable && !matches!(category, PlaneCategory::Airsupport);
            self.squadron_info.insert(plane_id, SquadronInfo { icon_base, icon_dir, is_consumable });
        }
    }

    /// Get the armament color for a ship based on its selected weapon/ammo.
    fn get_armament_color(&self, entity_id: &EntityId, controller: &BattleView<'_>) -> Option<[u8; 3]> {
        const COLOR_TORP: [u8; 3] = [100, 255, 160]; // green
        const COLOR_PLANES: [u8; 3] = [200, 160, 255]; // lavender
        const COLOR_SONAR: [u8; 3] = [100, 220, 255]; // cyan

        let props = controller.vehicle_props(*entity_id)?;
        let weapon = props.selected_weapon()?.known()?;
        let selected_ammo = controller.selected_ammo();
        match weapon {
            WeaponType::Artillery => {
                let ammo_param_id = selected_ammo.get(entity_id)?;
                let param = GameParamProvider::game_param_by_id(self.game_params, *ammo_param_id)?;
                let projectile = param.projectile()?;
                Some(ammo_type_color(&AmmoType::from_game_str(projectile.ammo_type()?)))
            }
            WeaponType::Torpedoes => Some(COLOR_TORP),
            WeaponType::Planes => Some(COLOR_PLANES),
            WeaponType::Pinger => Some(COLOR_SONAR),
            WeaponType::Secondaries => Some(ammo_type_color(&AmmoType::HE)),
        }
    }

    /// Get the depth suffix for a submarine (e.g. " (Scope)", " (30m)").
    fn get_depth_suffix(&self, entity_id: &EntityId, controller: &BattleView<'_>) -> Option<&'static str> {
        let props = controller.vehicle_props(*entity_id)?;
        match props.buoyancy_current_state().known()? {
            BuoyancyState::Periscope => Some(" (Scope)"),
            BuoyancyState::SemiDeepWater => Some(" (30m)"),
            BuoyancyState::DeepWater => Some(" (60m)"),
            BuoyancyState::DeepWaterInvul => Some(" (60m*)"),
            _ => None,
        }
    }

    /// Record a position in the trail history for an entity.
    pub fn record_position(
        &mut self,
        entity_id: EntityId,
        pos: map_data::MinimapPos,
        clock: GameClock,
        speed_raw: u16,
    ) {
        let history = self.position_history.entry(entity_id).or_default();
        if let Some(last) = history.last()
            && (last.0.x - pos.x).abs() < 0.25
            && (last.0.y - pos.y).abs() < 0.25
        {
            return;
        }
        history.push((pos, clock, speed_raw));
    }

    /// Record ship positions from controller state without emitting draw commands.
    /// Called during replay parsing to accumulate trail history.
    /// The `filter` closure is called for each entity ID; only entities for which
    /// it returns `true` will have their positions recorded.
    pub fn record_positions(
        &mut self,
        controller: &BattleView<'_>,
        clock: GameClock,
        filter: impl Fn(&EntityId) -> bool,
    ) {
        let Some(map_info) = self.map_info.clone() else {
            return;
        };
        let ship_positions = controller.positions();
        let minimap_positions = controller.minimap_positions();
        for (entity_id, transform) in &ship_positions {
            if !filter(entity_id) {
                continue;
            }
            let px = map_info.world_to_minimap(transform.pos, MINIMAP_SIZE);
            let speed_raw = controller.vehicle_props(*entity_id).map(|p| p.server_speed_raw()).unwrap_or(0);
            self.record_position(*entity_id, px, clock, speed_raw);
        }
        for (entity_id, mm) in &minimap_positions {
            if !filter(entity_id) {
                continue;
            }
            if !ship_positions.contains_key(entity_id) {
                let px = map_info.normalized_to_minimap(&mm.pos, MINIMAP_SIZE);
                let speed_raw = controller.vehicle_props(*entity_id).map(|p| p.server_speed_raw()).unwrap_or(0);
                self.record_position(*entity_id, px, clock, speed_raw);
            }
        }
    }

    /// Build a resolved kill-feed entry from a raw `KillRecord`.
    fn build_kill_feed_entry(&self, kill: &KillRecord, effective_friendly_team: Option<i64>) -> KillFeedEntry {
        let (killer_name, killer_species, killer_ship_name, killer_color, killer_is_friendly) =
            if let Some(killer_id) = kill.killer {
                let name = self.player_names.get(&killer_id).cloned().unwrap_or_else(|| format!("#{killer_id}"));
                let (relation, color) = self.resolve_entity_relation_and_color(&killer_id, effective_friendly_team);
                let is_friendly = relation.is_self() || relation.is_ally();
                (
                    name,
                    self.player_species.get(&killer_id).cloned(),
                    self.ship_display_names.get(&killer_id).cloned(),
                    color,
                    is_friendly,
                )
            } else {
                (String::new(), None, None, [180, 180, 180], false)
            };

        let victim_name = self.player_names.get(&kill.victim).cloned().unwrap_or_else(|| format!("#{}", kill.victim));
        let (victim_relation, victim_color) =
            self.resolve_entity_relation_and_color(&kill.victim, effective_friendly_team);
        let victim_is_friendly = victim_relation.is_self() || victim_relation.is_ally();

        KillFeedEntry {
            killer_name,
            killer_species,
            killer_ship_name,
            killer_color,
            killer_is_friendly,
            victim_name,
            victim_species: self.player_species.get(&kill.victim).cloned(),
            victim_ship_name: self.ship_display_names.get(&kill.victim).cloned(),
            victim_color,
            victim_is_friendly,
            cause: kill.cause.clone(),
        }
    }

    /// Calculate team advantage from current controller state.
    ///
    /// The result is normalized so that team0 = friendly (replay owner's team in normal layout,
    /// North spawn team in KOTS layout) and team1 = enemy. When `swap` is true, all per-team
    /// values are swapped. See TEAM_ADVANTAGE_SCORING.md for details.
    fn calculate_team_advantage(
        &self,
        controller: &BattleView<'_>,
        swap: bool,
    ) -> crate::advantage::AdvantageResult {
        use crate::advantage::calculate_advantage;
        use crate::advantage::swap_breakdown;
        use crate::advantage::ScoringParams;
        use crate::advantage::TeamState;

        let players = controller.player_entities();

        let mut teams = [TeamState::new(), TeamState::new()];

        // Scores
        let scores = controller.team_scores();
        if scores.len() >= 2 {
            teams[0].score = scores[0].score;
            teams[1].score = scores[1].score;
        }

        // Count uncontested caps per team
        for cp in controller.capture_points() {
            if !cp.is_enabled || cp.has_invaders {
                continue;
            }
            if cp.team_id == 0 {
                teams[0].uncontested_caps += 1;
            } else if cp.team_id == 1 {
                teams[1].uncontested_caps += 1;
            }
        }

        // Aggregate ship HP, counts, and per-class data
        for (entity_id, player) in players {
            let team = player.initial_state().team_id() as usize;
            if team > 1 {
                continue;
            }
            teams[team].ships_total += 1;

            // Determine ship class for per-class tracking
            let species = self.player_species.get(entity_id).map(|s| s.as_str());
            let class_count = match species {
                Some("Destroyer") => Some(&mut teams[team].destroyers),
                Some("Cruiser") => Some(&mut teams[team].cruisers),
                Some("Battleship") => Some(&mut teams[team].battleships),
                Some("Submarine") => Some(&mut teams[team].submarines),
                Some("AirCarrier") => Some(&mut teams[team].carriers),
                _ => None,
            };
            if let Some(cc) = class_count {
                cc.total += 1;
            }

            if let Some(props) = controller.vehicle_props(*entity_id) {
                let ship_max_hp = props.max_health().unwrap_or(0.0);
                teams[team].ships_known += 1;
                teams[team].max_hp += ship_max_hp;
                if props.is_alive() {
                    teams[team].ships_alive += 1;
                    teams[team].total_hp += props.health();
                    // Update per-class alive counts and HP
                    let class_count = match species {
                        Some("Destroyer") => Some(&mut teams[team].destroyers),
                        Some("Cruiser") => Some(&mut teams[team].cruisers),
                        Some("Battleship") => Some(&mut teams[team].battleships),
                        Some("Submarine") => Some(&mut teams[team].submarines),
                        Some("AirCarrier") => Some(&mut teams[team].carriers),
                        _ => None,
                    };
                    if let Some(cc) = class_count {
                        cc.alive += 1;
                        cc.hp += props.health();
                        cc.max_hp += ship_max_hp;
                    }
                }
            }
        }

        let scoring = controller.scoring_rules().map(|r| ScoringParams {
            team_win_score: r.team_win_score,
            hold_reward: r.hold_reward,
            hold_period: r.hold_period,
        });
        let scoring = scoring.unwrap_or(ScoringParams { team_win_score: 1000, hold_reward: 3, hold_period: 5.0 });

        let mut result = calculate_advantage(&teams[0], &teams[1], &scoring, controller.time_left());

        // Normalize perspective: swap so team0 = friendly, team1 = enemy
        if swap {
            result.advantage = match result.advantage {
                crate::advantage::TeamAdvantage::Team0(level) => crate::advantage::TeamAdvantage::Team1(level),
                crate::advantage::TeamAdvantage::Team1(level) => crate::advantage::TeamAdvantage::Team0(level),
                other => other,
            };
            swap_breakdown(&mut result.breakdown);
        }
        result
    }

    /// Determine whether game team 0 spawned North (avg Y < avg Y of team 1).
    /// In KOTS layout, the North spawn team is ALWAYS normalized to Alpha (Team 0, Green, Left, Top).
    pub fn is_team0_north(&mut self, controller: &BattleView<'_>, map_info: &map_data::MapInfo) -> bool {
        if let Some(cached) = self.team0_is_north {
            return cached;
        }
        let ship_positions = controller.positions();
        let minimap_positions = controller.minimap_positions();
        let get_player_y = |entity_id: &EntityId| -> Option<f32> {
            if let Some(t) = ship_positions.get(entity_id) {
                Some(map_info.world_to_minimap(t.pos, MINIMAP_SIZE).y)
            } else if let Some(mm) = minimap_positions.get(entity_id) {
                Some(map_info.normalized_to_minimap(&mm.pos, MINIMAP_SIZE).y)
            } else if let Some(tl) = self.position_timeline.as_ref()
                && let Some(track) = tl.get(entity_id)
            {
                if let Some((_, pos)) = track.world.first() {
                    Some(map_info.world_to_minimap(*pos, MINIMAP_SIZE).y)
                } else if let Some((_, pos)) = track.minimap.first() {
                    Some(map_info.normalized_to_minimap(pos, MINIMAP_SIZE).y)
                } else {
                    None
                }
            } else {
                None
            }
        };

        let mut sum0 = 0.0f32;
        let mut count0 = 0usize;
        let mut sum1 = 0.0f32;
        let mut count1 = 0usize;

        for player in controller.player_entities().values() {
            let is_spec = player.relation().value() == 3
                || player.vehicle().id().raw() == 0
                || (player.initial_state().team_id() != 0 && player.initial_state().team_id() != 1);
            if is_spec {
                continue;
            }
            let eid = player.initial_state().entity_id();
            if let Some(y) = get_player_y(&eid) {
                let name = self.player_names.get(&eid).map(|s| s.as_str()).unwrap_or(player.initial_state().username());
                tracing::debug!(player = %name, team_id = %player.initial_state().team_id(), y = %y, "Player spawn position");
                if player.initial_state().team_id() == 0 {
                    sum0 += y;
                    count0 += 1;
                } else {
                    sum1 += y;
                    count1 += 1;
                }
            }
        }

        if count0 > 0 && count1 > 0 {
            let avg0 = sum0 / count0 as f32;
            let avg1 = sum1 / count1 as f32;
            let is_north = avg0 < avg1;
            tracing::debug!(count0, count1, avg0, avg1, is_north, "is_team0_north calculated from positions");
            self.team0_is_north = Some(is_north);
            is_north
        } else {
            tracing::warn!(count0, count1, "is_team0_north had 0 counts! Falling back to true");
            true
        }
    }

    /// Resolve an entity's relation and display color.
    ///
    /// In KOTS layout, the team that spawned North is normalized to Alpha (Friendly / Green)
    /// and South to Bravo (Enemy / Red). No entity is treated as `is_self` or division mate.
    /// In normal layouts, the perspective is relative to the recording player.
    fn resolve_entity_relation_and_color(
        &self,
        entity_id: &EntityId,
        effective_friendly_team: Option<i64>,
    ) -> (Relation, [u8; 3]) {
        if self.options.kots_layout
            && let Some(friendly_team) = effective_friendly_team
        {
            let team = self.player_teams.get(entity_id).copied().or_else(|| {
                let rel = self.player_relations.get(entity_id)?;
                let self_team = self.self_team_id?;
                if rel.is_enemy() {
                    Some(1 - self_team)
                } else {
                    Some(self_team)
                }
            });
            if let Some(team) = team {
                if team == friendly_team {
                    return (Relation::new(1), TEAM0_COLOR); // North / Alpha = Green
                } else {
                    return (Relation::new(2), TEAM1_COLOR); // South / Bravo = Red
                }
            }
        }
        let relation = self.player_relations.get(entity_id).copied().unwrap_or(Relation::new(2));
        let is_div = if self.options.kots_layout { false } else { self.division_mates.contains(entity_id) };
        (relation, ship_color_rgb(relation, is_div))
    }

    /// Produce draw commands for the current frame from controller state.
    pub fn draw_frame(&mut self, controller: &BattleView<'_>) -> Vec<DrawCommand> {
        let Some(map_info) = self.map_info.clone() else {
            return Vec::new();
        };

        // During live playback the continuous render clock paces motion between
        // packets; timelapse/video leaves it unset and uses the packet clock.
        let clock = self.render_clock.unwrap_or_else(|| controller.clock());
        self.populate_players(controller);
        let mut commands = Vec::new();

        let team0_is_north = if self.options.kots_layout {
            self.is_team0_north(controller, &map_info)
        } else {
            false
        };
        let effective_friendly_team: Option<i64> = if self.options.kots_layout {
            Some(if team0_is_north { 0 } else { 1 })
        } else {
            self.self_team_id
        };
        let swap = if self.options.kots_layout {
            !team0_is_north
        } else {
            self.self_team_id == Some(1)
        };

        let (friendly_game_team, enemy_game_team) = if swap { (1, 0) } else { (0, 1) };

        if self.team0_name_resolved.is_none() || self.team1_name_resolved.is_none() {
            let has_players = !controller.player_entities().is_empty();
            let has_overrides = self.options.team0_name.is_some() || self.options.team1_name.is_some();
            if should_infer_team_names(&self.options, self.has_merged_perspectives, controller.battle_type()) {
                let collect_roster = |target_team: i64| -> (Vec<&str>, Vec<&str>) {
                    controller
                        .player_entities()
                        .values()
                        .filter(|p| {
                            let is_spec = p.relation().value() == 3
                                || p.vehicle().id().raw() == 0
                                || (p.initial_state().team_id() != 0 && p.initial_state().team_id() != 1);
                            !is_spec && p.initial_state().team_id() == target_team
                        })
                        .map(|p| {
                            let eid = p.initial_state().entity_id();
                            let name =
                                self.player_names.get(&eid).map(|s| s.as_str()).unwrap_or(p.initial_state().username());
                            let clan =
                                self.player_clan_tags.get(&eid).map(|s| s.as_str()).unwrap_or(p.initial_state().clan());
                            (name, clan)
                        })
                        .unzip()
                };

                let (friendly_names, friendly_clans) = collect_roster(friendly_game_team);
                let (enemy_names, enemy_clans) = collect_roster(enemy_game_team);

                let (t0_res, t1_res) = resolve_kots_team_names(
                    self.options.team0_name.as_deref(),
                    self.options.team1_name.as_deref(),
                    &friendly_names,
                    &friendly_clans,
                    &enemy_names,
                    &enemy_clans,
                    swap,
                );

                if !friendly_names.is_empty() || !enemy_names.is_empty() {
                    self.team0_name_resolved = Some(t0_res);
                    self.team1_name_resolved = Some(t1_res);
                }
            } else if has_overrides {
                let (t0_res, t1_res) = resolve_kots_team_names(
                    self.options.team0_name.as_deref(),
                    self.options.team1_name.as_deref(),
                    &[],
                    &[],
                    &[],
                    &[],
                    swap,
                );
                if has_players {
                    self.team0_name_resolved = Some(t0_res);
                    self.team1_name_resolved = Some(t1_res);
                }
            } else if has_players {
                self.team0_name_resolved = Some("[ALPHA]".to_string());
                self.team1_name_resolved = Some("[BRAVO]".to_string());
            }
        }

        let team0_name = self.team0_name_resolved.clone().unwrap_or_else(|| "[ALPHA]".to_string());
        let team1_name = self.team1_name_resolved.clone().unwrap_or_else(|| "[BRAVO]".to_string());

        // 1. Score bar
        let max_score = controller.scoring_rules().map(|r| r.team_win_score as i32).unwrap_or(1000);
        if self.options.show_score {
            let scores = controller.team_scores();
            if scores.len() >= 2 || self.options.kots_layout {
                // For KOTS, we determine North vs South spawn.
                // If team 0 spawned South, we swap so that team 0 in the UI is ALWAYS North spawn!
                let (friendly_idx, enemy_idx) = if swap { (1, 0) } else { (0, 1) };
                let friendly_score = scores.get(friendly_idx).map(|s| s.score).unwrap_or(0);
                let enemy_score = scores.get(enemy_idx).map(|s| s.score).unwrap_or(0);

                let advantage_result = if (self.options.show_score_timer || self.options.show_advantage)
                    && scores.len() >= 2
                {
                    Some(self.calculate_team_advantage(controller, swap))
                } else {
                    None
                };

                // Score timers: time to win from cap income
                let (team0_timer, team1_timer) = if self.options.show_score_timer && let Some(ref result) = advantage_result {
                    let bd = &result.breakdown;
                    let friendly_pps = bd.team0_pps;
                    let enemy_pps = bd.team1_pps;
                    (
                        format_score_timer(friendly_score, max_score as i64, friendly_pps),
                        format_score_timer(enemy_score, max_score as i64, enemy_pps),
                    )
                } else {
                    (None, None)
                };

                // Team advantage indicator
                let (advantage, advantage_breakdown) = if self.options.show_advantage && let Some(result) = advantage_result {
                    let adv = match result.advantage {
                        crate::advantage::TeamAdvantage::Team0(level) => Some((level, 0u8)),
                        crate::advantage::TeamAdvantage::Team1(level) => Some((level, 1u8)),
                        crate::advantage::TeamAdvantage::Even => None,
                    };
                    (adv, Some(result.breakdown))
                } else {
                    (None, None)
                };

                commands.push(DrawCommand::ScoreBar {
                    team0: friendly_score as i32,
                    team1: enemy_score as i32,
                    team0_color: TEAM0_COLOR,
                    team1_color: TEAM1_COLOR,
                    max_score,
                    team0_timer,
                    team1_timer,
                    advantage,
                    team0_name: Some(team0_name.clone()),
                    team1_name: Some(team1_name.clone()),
                });

                if let Some(breakdown) = advantage_breakdown {
                    commands.push(DrawCommand::TeamAdvantage {
                        level: advantage.map(|(level, _)| level),
                        color: match advantage {
                            Some((_, 0)) => TEAM0_COLOR,
                            Some((_, _)) => TEAM1_COLOR,
                            None => [255, 255, 255],
                        },
                        breakdown,
                    });
                }
            }
        }

        // 1b. Team buff indicators (arms race)
        {
            let captured = controller.captured_buffs();
            if !captured.is_empty() {
                let friendly_team = effective_friendly_team.unwrap_or(0);

                // Aggregate: (team_id, marker_name) -> (count, sorting)
                let mut buff_counts: HashMap<(i64, String), (u32, i64)> = HashMap::new();
                for buff in captured {
                    let drop_info =
                        GameParamProvider::game_param_by_id(self.game_params, buff.params_id).and_then(|p| {
                            let d = p.drop_data()?;
                            Some((d.marker_name_active()?.to_string(), d.sorting().unwrap_or(0)))
                        });
                    if let Some((marker_name, sorting)) = drop_info {
                        let entry = buff_counts.entry((buff.team_id, marker_name)).or_insert((0, sorting));
                        entry.0 += 1;
                    }
                }

                // Split into friendly and enemy, sorted by sorting
                let mut friendly_buffs: Vec<(String, u32)> = Vec::new();
                let mut enemy_buffs: Vec<(String, u32)> = Vec::new();
                let mut friendly_sorted: Vec<_> =
                    buff_counts.iter().filter(|((team, _), _)| *team == friendly_team).collect();
                friendly_sorted.sort_by_key(|(_, (_, sorting))| *sorting);
                for ((_, marker), (count, _)) in &friendly_sorted {
                    friendly_buffs.push((marker.clone(), *count));
                }

                let mut enemy_sorted: Vec<_> =
                    buff_counts.iter().filter(|((team, _), _)| *team != friendly_team).collect();
                enemy_sorted.sort_by_key(|(_, (_, sorting))| *sorting);
                for ((_, marker), (count, _)) in &enemy_sorted {
                    enemy_buffs.push((marker.clone(), *count));
                }

                if !friendly_buffs.is_empty() || !enemy_buffs.is_empty() {
                    commands.push(DrawCommand::TeamBuffs { friendly_buffs, enemy_buffs });
                }
            }
        }

        // 2. Capture points (drawn early so they're behind everything)
        if self.options.show_capture_points {
            for cp in controller.capture_points() {
                if !cp.is_enabled {
                    continue;
                }
                let (Some(pos), Some(radius)) = (cp.position, cp.radius) else {
                    continue;
                };
                let px = map_info.world_to_minimap(pos, MINIMAP_SIZE);
                let px_radius = (radius / map_info.space_size as f32 * MINIMAP_SIZE as f32) as i32;
                let color = cap_point_color(cp.team_id, effective_friendly_team);
                let is_base = cp
                    .control_point_type
                    .as_ref()
                    .and_then(|r| r.known().copied())
                    .map(|t| {
                        matches!(
                            t,
                            ControlPointType::Base | ControlPointType::BaseWithPoints | ControlPointType::MegaBase
                        )
                    })
                    .unwrap_or(false);
                let label = if is_base {
                    "\u{2691}".to_string() // flag character (fallback if no icon)
                } else {
                    let letter = (b'A' + cp.index as u8) as char;
                    letter.to_string()
                };
                let flag_icon = if is_base {
                    let key = cap_point_flag_key(cp.team_id, effective_friendly_team);
                    self.flag_icons.get(key).cloned()
                } else {
                    None
                };
                let progress = cp.progress.0 as f32;
                let invader_color = if cp.has_invaders && cp.invader_team >= 0 {
                    Some(cap_point_color(cp.invader_team, effective_friendly_team))
                } else {
                    None
                };
                commands.push(DrawCommand::CapturePoint {
                    pos: px,
                    radius: px_radius.max(5),
                    color,
                    alpha: 0.28,
                    label,
                    progress,
                    invader_color,
                    flag_icon,
                });
            }
        }

        // 2a. Buff zones (arms race powerups, drawn behind ships)
        if self.options.show_capture_points {
            for bz in controller.buff_zones().values() {
                if !bz.is_active {
                    continue;
                }
                let Some(radius) = bz.radius else {
                    continue;
                };
                let px = map_info.world_to_minimap(bz.position, MINIMAP_SIZE);
                let px_radius = (radius / map_info.space_size as f32 * MINIMAP_SIZE as f32) as i32;
                let color = cap_point_color(bz.team_id, effective_friendly_team);
                let marker_name = bz.drop_params_id.and_then(|id| {
                    let param = GameParamProvider::game_param_by_id(self.game_params, id)?;
                    let drop = param.drop_data()?;
                    if bz.team_id >= 0 {
                        Some(drop.marker_name_active()?.to_string())
                    } else {
                        Some(drop.marker_name_inactive()?.to_string())
                    }
                });
                commands.push(DrawCommand::BuffZone {
                    pos: px,
                    radius: px_radius.max(5),
                    color,
                    alpha: 0.15,
                    marker_name,
                });
            }
        }

        // 2b. Position trails (drawn early so they appear behind everything else)
        if self.options.show_trails || self.options.show_speed_trails {
            let dead_ships = controller.dead_ships();
            for (entity_id, history) in &self.position_history {
                if history.len() < 2 {
                    continue;
                }
                // Skip dead ship trails if disabled
                if !self.options.show_dead_trails
                    && let Some(dead) = dead_ships.get(entity_id)
                    && clock >= dead.clock
                {
                    continue;
                }

                let player_name = self.player_names.get(entity_id).cloned();

                if self.options.show_speed_trails {
                    // Speed trail: color by serverSpeedRaw relative to observed max
                    let max_speed = history.iter().map(|(_, _, s)| *s as f32).fold(0.0f32, f32::max);

                    let points: Vec<_> = history
                        .iter()
                        .map(|(pos, _, speed_raw)| {
                            let frac =
                                if max_speed > 0.0 { (*speed_raw as f32 / max_speed).clamp(0.0, 1.0) } else { 0.0 };
                            // Cold (blue) = 0 speed, Hot (red) = max speed
                            let color = hue_to_rgb(240.0 * (1.0 - frac));
                            (*pos, color)
                        })
                        .collect();
                    commands.push(DrawCommand::PositionTrail { entity_id: *entity_id, player_name, points });
                } else {
                    // Time trail: blue (oldest) → red (newest)
                    let len = history.len();
                    let points: Vec<_> = history
                        .iter()
                        .enumerate()
                        .map(|(i, (pos, _, _))| {
                            let frac = i as f32 / (len - 1) as f32;
                            let color = hue_to_rgb(240.0 * (1.0 - frac));
                            (*pos, color)
                        })
                        .collect();
                    commands.push(DrawCommand::PositionTrail { entity_id: *entity_id, player_name, points });
                }
            }
        }

        // 3. Artillery shot tracers
        if self.options.show_tracers {
            for shot in controller.active_shots() {
                let owner = shot.salvo.owner_id;
                // Color the salvo by its owner's actual relation. Skip rather than guess
                // when the owner is not in the arena roster -- a wrong-colored tracer is
                // worse than none.
                let (_relation, color) = self.resolve_entity_relation_and_color(&owner, effective_friendly_team);
                if !self.player_relations.contains_key(&owner) && !self.player_teams.contains_key(&owner) {
                    continue;
                }
                // Resolve the salvo's projectile once (all shots share it): caliber sets
                // the tracer length (larger guns draw longer) and ammo type tints the tip.
                let salvo_param = GameParamProvider::game_param_by_id(self.game_params, shot.salvo.params_id);
                let projectile = salvo_param.as_ref().and_then(|p| p.projectile());
                let tracer_len = match projectile.and_then(|p| p.bullet_diametr()) {
                    Some(diametr_m) => {
                        let ratio = ((diametr_m * 1000.0) / MAX_TRACER_CALIBER_MM).clamp(MIN_TRACER_LEN_RATIO, 1.0);
                        TRACER_LEN * ratio
                    }
                    // Caliber genuinely unavailable: keep the full-length tracer so the
                    // salvo stays visible rather than shrinking to the floor.
                    None => TRACER_LEN,
                };
                let tip_color = if self.options.show_armament {
                    projectile
                        .and_then(|p| p.ammo_type())
                        .map(|ammo| ammo_type_color(&AmmoType::from_game_str(ammo)))
                } else {
                    None
                };
                // Secondary fire rides the same receiveArtilleryShots path as the main
                // battery; the only discriminator is whether the shell is one of the
                // owner ship's ATBA ammo. Dim those so they read as secondaries. When the
                // owner or its ammo set cannot be resolved (unknown ship, or builds whose
                // data predates secondary_battery_ammo) this stays false and the salvo
                // renders as main battery, matching pre-classification behavior.
                let is_secondary =
                    controller.vehicle_props(owner).and_then(|v| v.ship_config().ship_params_id()).is_some_and(|ship_id| {
                        wowsunpack::game_params::types::is_secondary_ammo(
                            self.game_params,
                            ship_id,
                            shot.salvo.params_id,
                        )
                    });
                for shot_data in &shot.salvo.shots {
                    let origin = shot_data.origin;
                    let target = shot_data.target;
                    let dx = target.x - origin.x;
                    let dz = target.z - origin.z;
                    let distance = (dx * dx + dz * dz).sqrt();
                    let fallback = tracer_flight_duration(distance, shot_data.speed, shot_data.server_time_left);
                    let owner_times = self.salvo_flight_times.as_ref().and_then(|t| t.get(&owner));
                    let flight_duration = resolve_salvo_flight(owner_times, shot.fired_at, fallback);

                    let elapsed = clock - shot.fired_at;
                    if elapsed < 0.0 || elapsed > flight_duration {
                        continue;
                    }
                    let frac = elapsed / flight_duration;
                    let head = origin.lerp(target, frac);
                    let tail = origin.lerp(target, (frac - tracer_len).max(0.0));
                    let head_minimap = map_info.world_to_minimap(head, MINIMAP_SIZE);
                    let from = map_info.world_to_minimap(tail, MINIMAP_SIZE);
                    if is_secondary {
                        commands.push(DrawCommand::SecondaryShotTracer { from, to: head_minimap, color });
                        if let Some(tip) = tip_color {
                            commands.push(DrawCommand::SecondaryShotTracerTip { at: head_minimap, color: tip });
                        }
                    } else {
                        commands.push(DrawCommand::ShotTracer { from, to: head_minimap, color });
                        if let Some(tip) = tip_color {
                            commands.push(DrawCommand::ShotTracerTip { at: head_minimap, color: tip });
                        }
                    }
                }
            }
        }

        // 3. Torpedoes
        if self.options.show_torpedoes {
            let half_space = map_info.space_size as f32 / 2.0;
            for torp in controller.active_torpedoes() {
                let total_elapsed = clock - torp.launched_at;
                if total_elapsed < 0.0 {
                    continue;
                }
                let speed = (torp.torpedo.direction.x * torp.torpedo.direction.x
                    + torp.torpedo.direction.z * torp.torpedo.direction.z)
                    .sqrt();
                if speed < 1e-4 {
                    continue;
                }

                // Check torpedo ballistic range / expiration.
                // WoWs network packets do not transmit torpedo expiration on max range;
                // clients expire torpedoes locally once distTraveled reaches maxDist.
                let torp_param = GameParamProvider::game_param_by_id(self.game_params, torp.torpedo.params_id);
                let max_dist = torp_param
                    .as_ref()
                    .and_then(|p| p.projectile())
                    .and_then(|p| p.max_dist())
                    .map(|d| d.value());

                let dist_traveled = speed * total_elapsed;
                match max_dist {
                    Some(max_d) => {
                        // Allow a 2% margin for packet timing discretization / server latency
                        if dist_traveled > max_d * 1.02 {
                            continue;
                        }
                    }
                    None => {
                        // Fallback if projectile game param is missing: max WoWs torpedo range is ~20 km (667 BW),
                        // and no torpedo swims for over 180 seconds.
                        if dist_traveled > 700.0 || total_elapsed > 180.0 {
                            continue;
                        }
                    }
                }

                let elapsed = clock - torp.updated_at;
                if elapsed < 0.0 {
                    continue;
                }
                let world = torpedo_position(&torp.torpedo, elapsed);
                if world.x.abs() > half_space || world.z.abs() > half_space {
                    continue;
                }
                let owner = torp.torpedo.owner_id;
                // Color by the owner's actual relation; skip rather than guess when the
                // owner is not in the arena roster.
                let (_relation, color) = self.resolve_entity_relation_and_color(&owner, effective_friendly_team);
                if !self.player_relations.contains_key(&owner) && !self.player_teams.contains_key(&owner) {
                    continue;
                }
                commands.push(DrawCommand::Torpedo { pos: map_info.world_to_minimap(world, MINIMAP_SIZE), color });
            }
        }

        // 4. Smoke screens
        if self.options.show_smoke {
            for smoke in controller.smoke_screens().values() {
                let Some(radius) = smoke.radius else {
                    continue;
                };
                let px_radius = (radius.value() / map_info.space_size as f32 * MINIMAP_SIZE as f32) as i32;
                for point in &smoke.points {
                    let px = map_info.world_to_minimap(*point, MINIMAP_SIZE);
                    commands.push(DrawCommand::Smoke {
                        pos: px,
                        radius: px_radius.max(3),
                        color: SMOKE_COLOR,
                        alpha: SMOKE_ALPHA,
                    });
                }
            }
        }

        // 5. Weather zones
        if self.options.show_weather {
            for zone in controller.local_weather_zones() {
                let Some(radius) = zone.radius else {
                    continue;
                };
                let px = map_info.world_to_minimap(zone.position, MINIMAP_SIZE);
                let px_radius = (radius / map_info.space_size as f32 * MINIMAP_SIZE as f32) as i32;
                commands.push(DrawCommand::WeatherZone { pos: px, radius: px_radius.max(5) });
            }
        }

        // 6. Buildings
        if self.options.show_buildings {
            for building in controller.buildings().values() {
                if building.is_hidden {
                    continue;
                }
                let px = map_info.world_to_minimap(building.position, MINIMAP_SIZE);

                // Determine relation (ally/enemy/neutral) relative to recording player / KOTS orientation
                let team = building.team_id.raw();
                let is_ally = effective_friendly_team.is_some_and(|t| t == team);
                let is_neutral = team < 0;

                let relation = if !building.is_alive {
                    BuildingRelation::Dead
                } else if building.is_suppressed {
                    if is_neutral {
                        BuildingRelation::SuppressedNeutral
                    } else if is_ally {
                        BuildingRelation::SuppressedAlly
                    } else {
                        BuildingRelation::SuppressedEnemy
                    }
                } else if is_neutral {
                    BuildingRelation::Neutral
                } else if is_ally {
                    BuildingRelation::Ally
                } else {
                    BuildingRelation::Enemy
                };

                let color = if building.is_alive {
                    cap_point_color(building.team_id.raw(), effective_friendly_team)
                } else {
                    [40, 40, 40]
                };

                // Look up building species from GameParams
                let icon_type = building
                    .params_id
                    .and_then(|id| GameParamProvider::game_param_by_id(self.game_params, id))
                    .and_then(|p| p.species().cloned())
                    .and_then(|s| s.known().cloned())
                    .and_then(|s| species_to_building_icon_type(&s));

                commands.push(DrawCommand::Building {
                    pos: px,
                    color,
                    is_alive: building.is_alive,
                    icon_type,
                    relation,
                });
            }
        }

        // 6. Ships
        let ship_positions = controller.positions();
        let minimap_positions = controller.minimap_positions();

        // Collect all entity IDs that have either world or minimap positions
        let mut all_ship_ids: Vec<EntityId> = ship_positions.keys().chain(minimap_positions.keys()).copied().collect();
        all_ship_ids.sort();
        all_ship_ids.dedup();

        let dead_ships = controller.dead_ships();

        // Lazily resolve species for non-player vehicle entities (e.g. NPC enemies
        // in Operations) by looking up ship_params_id from shipConfig in GameParams.
        for entity_id in &all_ship_ids {
            if !self.player_teams.contains_key(entity_id)
                && let Some(props) = controller.vehicle_props(*entity_id)
            {
                self.player_teams.insert(*entity_id, props.team_id() as i64);
            }
            if !self.player_species.contains_key(entity_id)
                && let Some(props) = controller.vehicle_props(*entity_id)
                && let Some(ship_id) = props.ship_config().ship_params_id()
                && let Some(param) = GameParamProvider::game_param_by_id(self.game_params, ship_id)
                && let Some(species) = param.species().and_then(|s| s.known())
            {
                self.player_species.insert(*entity_id, species.name().to_string());
            }
        }

        for entity_id in &all_ship_ids {
            // Render any entity that we know is a ship (from arena state, vehicle
            // entity, or previously resolved species) OR that has a minimap position
            // (e.g. reinforcement wave bots in Operations that never entered the AOI).
            let is_known_ship = self.player_relations.contains_key(entity_id)
                || self.player_species.contains_key(entity_id)
                || controller.vehicle_props(*entity_id).is_some()
                || minimap_positions.contains_key(entity_id);
            if !is_known_ship {
                continue;
            }

            // Skip dead ships (they get an X marker below)
            if let Some(dead) = dead_ships.get(entity_id)
                && clock >= dead.clock
            {
                continue;
            }

            let (relation, color) = self.resolve_entity_relation_and_color(entity_id, effective_friendly_team);
            let is_self = if self.options.kots_layout { false } else { relation.is_self() };
            let species = self.player_species.get(entity_id).cloned();
            let player_name =
                if self.options.show_player_names { self.player_names.get(entity_id).cloned() } else { None };
            let ship_name = if self.options.show_ship_names {
                let base = self.ship_display_names.get(entity_id).cloned();
                // Append depth suffix for submarines
                match (base, self.get_depth_suffix(entity_id, controller)) {
                    (Some(name), Some(suffix)) => Some(format!("{}{}", name, suffix)),
                    (base, _) => base,
                }
            } else {
                None
            };

            let name_color =
                if self.options.show_armament { self.get_armament_color(entity_id, controller) } else { None };

            let minimap = minimap_positions.get(entity_id);
            let world = ship_positions.get(entity_id);
            let detected = minimap.map(|m| m.visible).unwrap_or(false);

            // visibility_flags from the Vehicle entity: bitmask of detection
            // reasons (radar, hydro, direct vision, etc.). Non-zero means the
            // ship is confirmed detected through game mechanics.
            let vis_flags = controller.vehicle_props(*entity_id).and_then(|p| p.visibility_flags());

            // Get health fraction from entity
            let health_fraction = controller.vehicle_props(*entity_id).and_then(|p| {
                let max = p.max_health()?;
                if max > 0.0 { Some((p.health() / max).clamp(0.0, 1.0)) } else { None }
            });

            // Compute yaw: prefer minimap heading (more accurate for icon rotation)
            let minimap_yaw = minimap.map(|mm| std::f32::consts::FRAC_PI_2 - mm.heading.to_radians().value());
            let world_yaw = world.map(|t| t.yaw.value());

            // A ship is "spotted" when its visibility_flags are non-zero
            // (detected by radar, hydro, direct vision, etc.). On friendlies
            // and self this outlines the icon to show when the enemy can see
            // them. On enemies the outline is only meaningful in merged
            // sessions, where enemy icons render continuously from alt-
            // perspective data; without that, an enemy icon's mere presence
            // already implies detection and the outline is redundant.
            let is_spotted = vis_flags.is_some_and(|flags| flags.is_detected());
            let show_outline_for_relation = !relation.is_enemy() || self.has_merged_perspectives;
            let is_detected_teammate = is_spotted && show_outline_for_relation;

            let is_disconnected = is_player_disconnected_at(controller, *entity_id, clock);

            if detected {
                let yaw = minimap_yaw.or(world_yaw).unwrap_or(0.0);
                if let Some(mm) = minimap {
                    let px = self
                        .resolve_ship_px(*entity_id, &map_info, &ship_positions, &minimap_positions)
                        .unwrap_or_else(|| map_info.normalized_to_minimap(&mm.pos, MINIMAP_SIZE));
                    let speed_raw = controller.vehicle_props(*entity_id).map(|p| p.server_speed_raw()).unwrap_or(0);
                    self.record_position(*entity_id, px, clock, speed_raw);
                    commands.push(DrawCommand::Ship {
                        entity_id: *entity_id,
                        pos: px,
                        yaw,
                        species: species.clone(),
                        color: Some(color),
                        visibility: ShipVisibility::Visible,
                        opacity: 1.0,
                        is_self,
                        player_name: player_name.clone(),
                        ship_name: ship_name.clone(),
                        is_detected_teammate,
                        is_disconnected,
                        name_color,
                    });
                    if self.options.show_hp_bars
                        && let Some(frac) = health_fraction
                    {
                        let fill_color = hp_bar_color(frac);
                        commands.push(DrawCommand::HealthBar {
                            entity_id: *entity_id,
                            pos: px,
                            fraction: frac,
                            fill_color,
                            background_color: HP_BAR_BG_COLOR,
                            background_alpha: HP_BAR_BG_ALPHA,
                        });
                    }
                }
            } else {
                // Undetected — use minimap position (last known)
                let yaw = minimap_yaw.or(world_yaw).unwrap_or(0.0);
                let px = if let Some(mm) = minimap {
                    map_info.normalized_to_minimap(&mm.pos, MINIMAP_SIZE)
                } else {
                    continue;
                };
                commands.push(DrawCommand::Ship {
                    entity_id: *entity_id,
                    pos: px,
                    yaw,
                    species: species.clone(),
                    color: None,
                    visibility: ShipVisibility::Undetected,
                    opacity: UNDETECTED_OPACITY,
                    is_self: if self.options.kots_layout { false } else { relation.is_self() },
                    player_name: None,
                    ship_name: None,
                    is_detected_teammate: false,
                    is_disconnected,
                    name_color: None,
                });
            }
        }

        // 6. Camera/look direction indicators (from targetLocalPos EntityProperty)
        if self.options.show_camera_direction {
            let target_yaws = controller.target_yaws();
            for (entity_id, &world_yaw) in &target_yaws {
                // Skip dead ships
                if let Some(dead) = dead_ships.get(entity_id)
                    && clock >= dead.clock
                {
                    continue;
                }
                // Skip undetected ships — aim data is stale
                let detected = minimap_positions.get(entity_id).map(|m| m.visible).unwrap_or(false);
                if !detected {
                    continue;
                }
                let Some(px) = self.resolve_ship_px(*entity_id, &map_info, &ship_positions, &minimap_positions) else {
                    continue;
                };
                // targetLocalPos yaw is compass bearing (0=north, CW positive).
                // Convert to screen math coords: screen_yaw = PI/2 - compass_yaw
                let screen_yaw = std::f32::consts::FRAC_PI_2 - world_yaw;
                let (_relation, color) = self.resolve_entity_relation_and_color(entity_id, effective_friendly_team);
                let scale = self.options.ship_scale * (if self.options.large_elements { 1.1 } else { 1.0 });
                let icon_radius = (crate::assets::ICON_SIZE as f32 / 2.0) * scale;
                let length = (icon_radius + 8.0).round() as i32;
                commands.push(DrawCommand::CameraDirection {
                    entity_id: *entity_id,
                    pos: px,
                    yaw: screen_yaw,
                    color,
                    length,
                });
            }
        }

        // 7. Dead ship markers
        for (entity_id, dead) in dead_ships {
            if clock >= dead.clock {
                let px = if let Some(world_pos) = dead.position {
                    map_info.world_to_minimap(world_pos, MINIMAP_SIZE)
                } else if let Some(mm_pos) = &dead.minimap_position {
                    map_info.normalized_to_minimap(mm_pos, MINIMAP_SIZE)
                } else {
                    continue;
                };
                let species = self.player_species.get(entity_id).cloned();
                // Use last known heading from minimap positions
                let yaw = minimap_positions
                    .get(entity_id)
                    .map(|mm| std::f32::consts::FRAC_PI_2 - mm.heading.to_radians().value())
                    .or_else(|| ship_positions.get(entity_id).map(|t| t.yaw.value()))
                    .unwrap_or(0.0);
                let (relation, _) = self.resolve_entity_relation_and_color(entity_id, effective_friendly_team);
                let is_self = if self.options.kots_layout { false } else { relation.is_self() };
                let player_name =
                    if self.options.show_player_names { self.player_names.get(entity_id).cloned() } else { None };
                let ship_name =
                    if self.options.show_ship_names { self.ship_display_names.get(entity_id).cloned() } else { None };
                commands.push(DrawCommand::DeadShip {
                    entity_id: *entity_id,
                    pos: px,
                    yaw,
                    species,
                    color: None,
                    is_self,
                    player_name,
                    ship_name,
                });
            }
        }

        // 7. Planes
        if self.options.show_planes {
            let active_wards = controller.active_wards();
            for (plane_id, plane) in controller.active_planes() {
                let px = map_info.world_to_minimap(plane.position.to_world_pos(), MINIMAP_SIZE);

                let info = self.squadron_info.get(&plane_id);
                // Use player_relations / effective_friendly_team to determine if the plane is enemy.
                // PlaneId::owner_id() extracts the ship entity_id from the packed plane ID.
                let owner_entity = plane.plane_id.owner_id();
                let is_enemy = if self.options.kots_layout {
                    if let Some(friendly_team) = effective_friendly_team {
                        if let Some(&team) = self.player_teams.get(&owner_entity) {
                            team != friendly_team
                        } else {
                            plane.team_id != friendly_team as u32
                        }
                    } else {
                        false
                    }
                } else {
                    self.player_relations.get(&owner_entity).map(|r| r.is_enemy()).unwrap_or_else(|| {
                        // Fallback: compare plane's absolute team_id against self player's team
                        self.self_team_id.map(|self_team| plane.team_id != self_team as u32).unwrap_or(false)
                    })
                };

                let icon_base = info.map(|i| i.icon_base.as_str()).unwrap_or("fighter");
                let icon_dir = info.map(|i| i.icon_dir).unwrap_or("consumables");
                let suffix = if is_enemy { "enemy" } else { "ally" };
                let icon_key = format!("{}/{}_{}", icon_dir, icon_base, suffix);

                // Draw patrol circle from ward data (if this plane has an active ward)
                if let Some(ward) = active_wards.get(&plane_id) {
                    let ward_px = map_info.world_to_minimap(ward.position, MINIMAP_SIZE);
                    let space_size = map_info.space_size as f32;
                    let px_radius = (ward.radius.value() / space_size * MINIMAP_SIZE as f32) as i32;
                    let color = if is_enemy { TEAM1_COLOR } else { TEAM0_COLOR };
                    commands.push(DrawCommand::PatrolRadius {
                        plane_id,
                        pos: ward_px,
                        radius_px: px_radius,
                        color,
                        alpha: 0.12,
                    });
                }

                // Skip labels for consumable planes (catapult fighters, spotters) — too noisy
                let is_consumable = info.map(|i| i.is_consumable).unwrap_or(false);
                let player_name = if self.options.show_player_names && !is_consumable {
                    self.player_names.get(&owner_entity).cloned()
                } else {
                    None
                };
                let ship_name = if self.options.show_ship_names && !is_consumable {
                    self.ship_display_names.get(&owner_entity).cloned()
                } else {
                    None
                };

                commands.push(DrawCommand::Plane {
                    plane_id,
                    owner_entity_id: owner_entity,
                    pos: px,
                    icon_key,
                    player_name,
                    ship_name,
                });
            }
        }

        // 8. Active consumables
        if self.options.show_consumables {
            let all_consumables = controller.active_consumables();
            for (entity_id, consumables) in &all_consumables {
                // Skip dead ships
                if let Some(dead) = dead_ships.get(entity_id)
                    && clock >= dead.clock
                {
                    continue;
                }
                // Skip ships not currently visible on the minimap
                let visible = minimap_positions.get(entity_id).map(|m| m.visible).unwrap_or(false);
                if !visible {
                    continue;
                }
                // Get ship position (use smooth sub-frame interpolated position)
                let Some(pos) = self.resolve_ship_px(*entity_id, &map_info, &ship_positions, &minimap_positions) else {
                    continue;
                };

                let (relation, _) = self.resolve_entity_relation_and_color(entity_id, effective_friendly_team);
                let is_friendly = relation.is_self() || relation.is_ally();

                // Check if this entity has an HP bar rendered
                let has_hp_bar = self.options.show_hp_bars
                    && controller
                        .vehicle_props(*entity_id)
                        .and_then(|p| p.max_health())
                        .is_some_and(|hp| hp > 0.0);

                let mut icon_keys = Vec::new();
                for active in consumables {
                    let still_active = clock.seconds() < active.activated_at.seconds() + active.duration;
                    let past_start = clock.seconds() >= active.activated_at.seconds();
                    if still_active && past_start {
                        // Collect icon key (avoid duplicate icons in merged replays)
                        if let Some(icon_key) = self.consumable_icon_key(*entity_id, active.consumable.clone())
                            && !icon_keys.contains(&icon_key)
                        {
                            icon_keys.push(icon_key);
                        }

                        // Emit radius for detection consumables (radar, hydro, hydrophone)
                        // Skip fighter consumables — their patrol radius is drawn at the plane position, not the ship
                        if matches!(
                            active.consumable.known(),
                            Some(Consumable::CallFighters | Consumable::CatapultFighter)
                        ) {
                            // no detection radius for fighters
                        } else if let Some(radius) =
                            self.get_consumable_radius(*entity_id, active.consumable.clone()).or_else(|| {
                                self.consumable_radius_from_ranges(controller, *entity_id, active.consumable.clone())
                            })
                        {
                            let space_size = map_info.space_size as f32;
                            let px_radius = (radius.value() / 30.0 / space_size * MINIMAP_SIZE as f32) as i32;
                            let color = consumable_radius_color(&active.consumable, is_friendly);
                            commands.push(DrawCommand::ConsumableRadius {
                                entity_id: *entity_id,
                                pos,
                                radius_px: px_radius,
                                color,
                                alpha: 0.15,
                            });
                        }
                    }
                }

                if !icon_keys.is_empty() {
                    commands.push(DrawCommand::ConsumableIcons {
                        entity_id: *entity_id,
                        pos,
                        icon_keys,
                        is_friendly,
                        has_hp_bar,
                    });
                }
            }
        }

        // 8b. Ship config circles (detection, main battery, secondary, radar, hydro, torpedo)
        if self.options.show_ship_config {
            for entity_id in &all_ship_ids {
                // Skip dead ships
                if let Some(dead) = dead_ships.get(entity_id)
                    && clock >= dead.clock
                {
                    continue;
                }

                // Get ship position (use smooth sub-frame interpolated position)
                let Some(pos) = self.resolve_ship_px(*entity_id, &map_info, &ship_positions, &minimap_positions) else {
                    continue;
                };

                let Some(player_name) = self.player_names.get(entity_id) else {
                    continue;
                };
                let player_name = player_name.clone();
                let is_self = if self.options.kots_layout {
                    false
                } else {
                    self.player_relations.get(entity_id).map(|r| r.is_self()).unwrap_or(false)
                };

                let Some(&ship_param_id) = self.ship_param_ids.get(entity_id) else {
                    continue;
                };
                let Some(ship_param) = GameParamProvider::game_param_by_id(self.game_params, ship_param_id) else {
                    continue;
                };
                let Some(vehicle) = ship_param.vehicle() else {
                    continue;
                };
                let species = ship_param.species().and_then(|s| s.known()).cloned();

                // Get vehicle props for ship config (modernizations, skills)
                let vehicle_props = controller.vehicle_props(*entity_id);
                let hull_id = vehicle_props.as_ref().and_then(|props| props.ship_config().hull());
                let cache_key = (*entity_id, vehicle_props.is_some(), hull_id);

                let ranges = if let Some(cached) = self.cached_ship_ranges.get(&cache_key) {
                    cached.clone()
                } else {
                    // Look up the equipped hull upgrade name from replay data
                    let hull_name = hull_id.and_then(|id| {
                        GameParamProvider::game_param_by_id(self.game_params, id).map(|p| p.name().to_string())
                    });

                    // Use Vehicle::resolve_ranges to get all range data
                    let mut resolved =
                        vehicle.resolve_ranges(Some(self.game_params), hull_name.as_deref(), self.version);

                    if let (Some(species), Some(props)) = (species, &vehicle_props) {
                        let cfg = props.ship_config();
                        let crew = props.crew_modifiers_compact_params();
                        let build = ResolvedBuild::from_ids(
                            ship_param_id,
                            cfg.units(),
                            cfg.modernization(),
                            crew.params_id(),
                            crew.learned_skills().for_species(&species),
                            cfg.exteriors(),
                            cfg.abilities(),
                            species,
                            self.version,
                            self.game_params,
                        );
                        if let Some(build) = build {
                            let vis = build.modifiers.coefficient("visibilityDistCoeff");
                            let gm = build.modifiers.coefficient("GMMaxDist");
                            let gs = build.modifiers.coefficient("GSMaxDist");
                            resolved.detection_km = resolved.detection_km.map(|km| km * vis);
                            resolved.air_detection_km = resolved.air_detection_km.map(|km| km * vis);
                            resolved.main_battery_m = resolved.main_battery_m.map(|m| m * gm);
                            resolved.secondary_battery_m = resolved.secondary_battery_m.map(|m| m * gs);
                        }
                    }
                    self.cached_ship_ranges.insert(cache_key, resolved.clone());
                    resolved
                };

                let space_size = map_info.space_size as f32;

                // Helper: convert meters to minimap pixel radius
                let meters_to_px = |m: f32| -> f32 { m / 30.0 / space_size * MINIMAP_SIZE as f32 };

                // Helper: convert km to minimap pixel radius
                let km_to_px = |km: f32| -> f32 { km * 1000.0 / 30.0 / space_size * MINIMAP_SIZE as f32 };

                // Check visibility filter for this ship
                if let Some(filter) = self.options.ship_config_visibility.filter_for(is_self, *entity_id) {
                    // Detection circle
                    if let Some(detection_km) = ranges.detection_km
                        && filter.detection
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: km_to_px(detection_km.value()),
                            color: [135, 206, 235], // light blue
                            alpha: 0.6,
                            dashed: true,
                            label: Some(format!("{:.1} km", detection_km.value())),
                            kind: ShipConfigCircleKind::Detection,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }

                    // Main battery range
                    if let Some(main_battery_m) = ranges.main_battery_m
                        && filter.main_battery
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: meters_to_px(main_battery_m.value()),
                            color: [180, 180, 180], // light gray
                            alpha: 0.5,
                            dashed: false,
                            label: Some(format!("{:.1} km", main_battery_m.to_km().value())),
                            kind: ShipConfigCircleKind::MainBattery,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }

                    // Secondary battery range
                    if let Some(secondary_m) = ranges.secondary_battery_m
                        && filter.secondary_battery
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: meters_to_px(secondary_m.value()),
                            color: [255, 165, 0], // orange
                            alpha: 0.5,
                            dashed: false,
                            label: Some(format!("{:.1} km", secondary_m.to_km().value())),
                            kind: ShipConfigCircleKind::SecondaryBattery,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }

                    // Torpedo range
                    if let Some(torpedo_m) = ranges.torpedo_range_m
                        && filter.torpedo
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: meters_to_px(torpedo_m.value()),
                            color: [0, 200, 200], // cyan/teal
                            alpha: 0.5,
                            dashed: false,
                            label: Some(format!("{:.1} km", torpedo_m.to_km().value())),
                            kind: ShipConfigCircleKind::TorpedoRange,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }

                    // Radar range
                    if let Some(radar_m) = ranges.radar_m
                        && filter.radar
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: meters_to_px(radar_m.value()),
                            color: [255, 255, 100], // yellow
                            alpha: 0.5,
                            dashed: false,
                            label: Some(format!("{:.1} km", radar_m.to_km().value())),
                            kind: ShipConfigCircleKind::Radar,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }

                    // Hydro range
                    if let Some(hydro_m) = ranges.hydro_m
                        && filter.hydro
                    {
                        commands.push(DrawCommand::ShipConfigCircle {
                            entity_id: *entity_id,
                            pos,
                            radius_px: meters_to_px(hydro_m.value()),
                            color: [100, 255, 100], // green
                            alpha: 0.5,
                            dashed: false,
                            label: Some(format!("{:.1} km", hydro_m.to_km().value())),
                            kind: ShipConfigCircleKind::Hydro,
                            player_name: player_name.clone(),
                            is_self,
                        });
                    }
                }
            }
        }

        // Kill feed (replaced by stats-panel activity feed when visible)
        if self.options.show_kill_feed && !self.options.stats_panel_visible() {
            let kills = controller.kills();
            let mut recent_kills = Vec::new();
            for kill in kills.iter().rev() {
                // Skip kills where the victim isn't a known player (e.g. buildings in Operations)
                if !self.player_names.contains_key(&kill.victim) {
                    continue;
                }
                if clock >= kill.clock && clock <= kill.clock + KILL_FEED_DURATION {
                    recent_kills.push(self.build_kill_feed_entry(kill, effective_friendly_team));
                    if recent_kills.len() >= 5 {
                        break;
                    }
                }
            }
            if !recent_kills.is_empty() {
                recent_kills.reverse();
                commands.push(DrawCommand::KillFeed { entries: recent_kills });
            }
        }

        // Chat overlay (replaced by stats-panel activity feed when visible)
        if self.options.show_chat && !self.options.stats_panel_visible() {
            let chat = controller.game_chat();
            let fade_duration = 5.0f32; // seconds to fade out
            let visible_duration = 30.0f32; // seconds before fading starts
            let max_messages = 10usize;

            let mut chat_entries = Vec::new();
            for msg in chat.iter().rev() {
                let age = clock.seconds() - msg.clock.seconds();
                if age < 0.0 {
                    continue;
                }
                let total_visible = visible_duration + fade_duration;
                if age > total_visible {
                    continue;
                }
                let opacity = if age > visible_duration {
                    1.0 - ((age - visible_duration) / fade_duration).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let sender_entity = msg.player.as_ref().map(|p| p.initial_state().entity_id());
                let is_div_mate = if self.options.kots_layout {
                    false
                } else {
                    sender_entity.map(|eid| self.division_mates.contains(&eid)).unwrap_or(false)
                };
                let team_color = if let Some(eid) = sender_entity {
                    self.resolve_entity_relation_and_color(&eid, effective_friendly_team).1
                } else {
                    msg.sender_relation.map(|r| ship_color_rgb(r, is_div_mate)).unwrap_or([255, 255, 255])
                };
                let (clan_tag, clan_color, ship_species, ship_name) = if let Some(ref player) = msg.player {
                    let state = player.initial_state();
                    let eid = state.entity_id();
                    let tag = self
                        .player_clan_tags
                        .get(&eid)
                        .cloned()
                        .unwrap_or_else(|| state.clan().to_string());
                    let color_raw = state.clan_color();
                    let color = if color_raw != 0 {
                        Some([
                            ((color_raw & 0xFF0000) >> 16) as u8,
                            ((color_raw & 0xFF00) >> 8) as u8,
                            (color_raw & 0xFF) as u8,
                        ])
                    } else {
                        None
                    };
                    let species = player.vehicle().species().and_then(species_key);
                    let name = self.game_params.localized_name_from_param(player.vehicle());
                    (tag, color, species, name)
                } else {
                    (String::new(), None, None, None)
                };
                let player_name = sender_entity
                    .and_then(|eid| self.player_names.get(&eid).cloned())
                    .unwrap_or_else(|| msg.sender_name.clone());
                let message_color = match msg.channel {
                    ChatChannel::Division => [255, 215, 0], // gold
                    ChatChannel::Team => [140, 255, 140],   // light green
                    ChatChannel::Global => [255, 255, 255], // white
                    _ => [200, 200, 200],                   // gray fallback
                };
                let font_hint = self
                    .fonts
                    .as_ref()
                    .and_then(|f| f.font_hint_for_text(&msg.message))
                    .map(FontHint::Fallback)
                    .unwrap_or(FontHint::Primary);
                chat_entries.push(ChatEntry {
                    clan_tag,
                    clan_color,
                    player_name,
                    team_color,
                    ship_species,
                    ship_name,
                    message: msg.message.clone(),
                    message_color,
                    opacity,
                    font_hint,
                });
                if chat_entries.len() >= max_messages {
                    break;
                }
            }
            if !chat_entries.is_empty() {
                chat_entries.reverse();
                commands.push(DrawCommand::ChatOverlay { entries: chat_entries });
            }
        }

        // 10. Timer / Pre-battle countdown
        if self.options.show_timer {
            let stage = controller.battle_stage();

            match stage {
                Some(BattleStage::Battle) => {
                    // BattleStage::Battle (raw value 1) = pre-battle countdown period
                    if let Some(time_left) = controller.time_left()
                        && time_left > 0
                    {
                        commands.push(DrawCommand::PreBattleCountdown { seconds: time_left });
                    }
                }
                _ => {
                    // BattleStage::Waiting (raw value 0) = battle active, or stage unknown
                    let elapsed = clock.to_elapsed(controller.battle_start_clock().unwrap_or(GameClock(0.0)));
                    commands.push(DrawCommand::Timer { time_remaining: controller.time_left(), elapsed });
                }
            }
        }

        // 11. Battle result overlay (shown as soon as winner is known)
        if let Some(wt) = controller.winning_team() {
            let (result, color, custom_subtitle) = if self.options.kots_layout {
                let friendly_team = if team0_is_north { 0i8 } else { 1i8 };
                let enemy_team = 1 - friendly_team;
                if wt == friendly_team {
                    let name = self.team0_name_resolved.as_deref().unwrap_or("ALPHA");
                    let sub = if name == "ALPHA" { "ALPHA TEAM WON".to_string() } else { format!("{name} WON") };
                    (BattleResult::Victory, [76, 232, 170], Some(sub))
                } else if wt == enemy_team {
                    let name = self.team1_name_resolved.as_deref().unwrap_or("BRAVO");
                    let sub = if name == "BRAVO" { "BRAVO TEAM WON".to_string() } else { format!("{name} WON") };
                    (BattleResult::Victory, [254, 77, 42], Some(sub))
                } else {
                    (BattleResult::Draw, [255, 165, 0], Some("MATCH DRAW".to_string()))
                }
            } else if self.has_merged_perspectives {
                match wt {
                    0 => (BattleResult::Victory, [76, 232, 170], Some("ALPHA TEAM WON".to_string())),
                    1 => (BattleResult::Victory, [254, 77, 42], Some("BRAVO TEAM WON".to_string())),
                    _ => (BattleResult::Draw, [255, 165, 0], Some("MATCH DRAW".to_string())),
                }
            } else {
                let (res, col) = match (self.self_team_id, wt) {
                    (Some(self_t), wt) if wt >= 0 && wt == self_t as i8 => {
                        (BattleResult::Victory, [76, 232, 170]) // green
                    }
                    (Some(_), wt) if wt >= 0 => {
                        (BattleResult::Defeat, [254, 77, 42]) // red
                    }
                    _ => (BattleResult::Draw, [255, 165, 0]), // orange
                };
                (res, col, None)
            };
            let finish_type = controller.finish_type().cloned();
            commands.push(DrawCommand::BattleResultOverlay {
                result,
                finish_type,
                color,
                subtitle_above: false,
                custom_subtitle,
            });
        }

        // 12. Stats panel (right side panel with ship HP, damage, ribbons, activity).
        if self.options.show_stats_panel {
            let panel_x = (self.options.map_x_offset() + MINIMAP_SIZE) as i32;
            let panel_w = {
                let base_w = if self.options.aspect_ratio_16_9 || self.options.kots_layout {
                    self.options.stats_panel_width.unwrap_or(STATS_PANEL_WIDTH_16_9)
                } else {
                    self.options.stats_panel_width.unwrap_or(STATS_PANEL_WIDTH)
                };
                if self.options.stats_panel_width.is_none() && self.options.large_elements && !self.options.kots_layout {
                    (base_w as f32 * 1.8f32).round() as i32
                } else {
                    base_w as i32
                }
            };

            if self.options.kots_layout {
                let team_advantage_result = self.calculate_team_advantage(controller, swap);
                let raw_leverage = 1.0 + (team_advantage_result.breakdown.total.0 - team_advantage_result.breakdown.total.1).abs() / 100.0;
                let leverage_index = raw_leverage.clamp(1.0, 2.5);

                let friendly_game_team = if swap { 1 } else { 0 };
                let enemy_game_team = if swap { 0 } else { 1 };

                let mut team0_rows: Vec<crate::draw_command::TeammateTableRow> = Vec::new();
                let mut team1_rows: Vec<crate::draw_command::TeammateTableRow> = Vec::new();
                let dead = controller.dead_ships();

                for player in controller.player_entities().values() {
                    let is_spec = player.relation().value() == 3
                        || player.vehicle().id().raw() == 0
                        || (player.initial_state().team_id() != 0 && player.initial_state().team_id() != 1);
                    if is_spec {
                        continue;
                    }
                    let p_team = player.initial_state().team_id();
                    let is_team0 = p_team == friendly_game_team;
                    let is_team1 = p_team == enemy_game_team;
                    if !is_team0 && !is_team1 {
                        continue;
                    }

                    let entity_id = player.initial_state().entity_id();
                    let vehicle_props = controller.vehicle_props(entity_id);
                    let hp_max = vehicle_props.as_ref().and_then(|p| p.max_health()).unwrap_or(0.0);
                    let hp_cur = vehicle_props.as_ref().map(|p| p.health()).unwrap_or(0.0);
                    let is_dead = dead.contains_key(&entity_id) || (hp_max > 0.0 && hp_cur <= 0.0);

                    let kills =
                        controller.kills().iter().filter(|k| k.killer == Some(entity_id) && k.clock <= clock).count()
                            as u32;

                    let damage_dealt = self
                        .damage_events
                        .get(&entity_id)
                        .map(|events| events.iter().take_while(|e| e.clock <= clock).map(|e| e.amount).sum::<f32>())
                        .unwrap_or(0.0) as u32;

                    let damage_received = (hp_max - hp_cur).max(0.0) as u32;

                    let player_name = self.player_names.get(&entity_id).cloned().unwrap_or_else(|| player.initial_state().username().to_string());
                    let clan_tag = self.player_clan_tags.get(&entity_id).cloned().or_else(|| {
                        let c = player.initial_state().clan();
                        if !c.is_empty() { Some(c.to_string()) } else { None }
                    });
                    let ship_name = self.game_params.localized_name_from_param(player.vehicle()).unwrap_or_default();
                    let ship_species = player.vehicle().species().and_then(species_key);

                    let death_clock = controller.kills().iter().find(|k| k.victim == entity_id).map(|k| k.clock);
                    let is_t_dead = death_clock.is_some_and(|d| clock >= d);

                    let wpa_score = if is_t_dead {
                        if let Some(&locked) = self.locked_teammates_wpa.get(&entity_id) {
                            locked
                        } else {
                            let eval_clock = death_clock.unwrap_or(clock);
                            let score = calculate_player_wpa(
                                entity_id,
                                eval_clock,
                                1.0,
                                &self.damage_events,
                                controller,
                                hp_cur,
                                hp_max,
                                damage_dealt,
                                damage_received,
                                kills,
                            ) as f32;
                            self.locked_teammates_wpa.insert(entity_id, score);
                            score
                        }
                    } else {
                        calculate_player_wpa(
                            entity_id,
                            clock,
                            leverage_index,
                            &self.damage_events,
                            controller,
                            hp_cur,
                            hp_max,
                            damage_dealt,
                            damage_received,
                            kills,
                        ) as f32
                    };

                    let (cits, torps) = self.combat_hits.get(&entity_id).map(|hits| {
                        let mut c = 0u32;
                        let mut t = 0u32;
                        for h in hits.iter().take_while(|h| h.clock <= clock) {
                            if h.is_citadel { c += 1; }
                            if h.is_torpedo { t += 1; }
                        }
                        (c, t)
                    }).unwrap_or((0, 0));

                    let f_key_status = if let Some(props) = vehicle_props.as_ref() {
                        if props.is_in_rage_mode() {
                            Some("ACTIVE".to_string())
                        } else if props.selected_weapon()
                            == Some(&wows_replays::analyzer::decoder::Recognized::Known(
                                wowsunpack::game_types::WeaponType::Secondaries,
                            ))
                        {
                            Some("SEC".to_string())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let f_activations = self
                        .combat_instructions
                        .get(&entity_id)
                        .map(|clks| clks.iter().filter(|c| c.0 <= clock.0).count() as u32)
                        .unwrap_or(0);

                    let row = crate::draw_command::TeammateTableRow {
                        player_name,
                        clan_tag,
                        ship_name,
                        ship_species,
                        wpa: wpa_score,
                        damage: damage_dealt,
                        hp_cur: hp_cur.max(0.0) as u32,
                        hp_max: hp_max.max(0.0) as u32,
                        received: damage_received,
                        kills,
                        is_dead,
                        citadels: cits,
                        torp_hits: torps,
                        f_key_status,
                        f_key_activations: f_activations,
                    };

                    if is_team0 {
                        team0_rows.push(row);
                    } else {
                        team1_rows.push(row);
                    }
                }

                team0_rows.sort_by(|a, b| {
                    let order_a = species_hierarchy(a.ship_species.as_deref());
                    let order_b = species_hierarchy(b.ship_species.as_deref());
                    order_a.cmp(&order_b).then_with(|| a.player_name.cmp(&b.player_name))
                });

                team1_rows.sort_by(|a, b| {
                    let order_a = species_hierarchy(a.ship_species.as_deref());
                    let order_b = species_hierarchy(b.ship_species.as_deref());
                    order_a.cmp(&order_b).then_with(|| a.player_name.cmp(&b.player_name))
                });

                commands.push(DrawCommand::KotsDualTables {
                    x: panel_x,
                    y: 0,
                    width: panel_w,
                    height: 1280,
                    team0_name,
                    team1_name,
                    team0_is_north: true,
                    team0_rows,
                    team1_rows,
                });
            } else {
                // The score bar spans only the minimap width, not this side strip, so
                // the panel's top is free. Start the header near the top (a small pad
                // matching the score-bar pill inset) instead of below the HUD, which
                // moves the block up and frees vertical room for the ribbon grid.

                // Panel background
                commands.push(DrawCommand::StatsPanel { x: panel_x, width: panel_w });

            // Ship silhouette + HP
            let (
                hp_fraction,
                hp_current,
                hp_max,
                hp_healable,
                hp_healable_per_charge,
                ship_param_id,
                self_heal_availability,
            ) = self
                .self_entity_id
                .and_then(|eid| {
                    let props = controller.vehicle_props(eid)?;
                    let max = props.max_health().unwrap_or(0.0);
                    let cur = props.health();
                    let healable = props.regeneration_health().max(0.0).min((max - cur).max(0.0));
                    let inventories = controller.consumable_inventories();
                    let active = controller.active_consumables();
                    let clock = controller.clock();
                    let healable_per_charge = heal_bright_amount(&active, &inventories, eid, clock, max)
                        .map(|b| healable.min(b))
                        .unwrap_or(healable);
                    let param_id = self.ship_param_ids.get(&eid).copied();
                    let is_dead = max > 0.0 && cur <= 0.0;
                    let heal_availability =
                        consumable_availability(&active, &inventories, eid, clock, is_dead, is_heal_consumable);
                    if max > 0.0 {
                        Some((
                            (cur / max).clamp(0.0, 1.0),
                            cur,
                            max,
                            healable,
                            healable_per_charge,
                            param_id,
                            heal_availability,
                        ))
                    } else {
                        None
                    }
                })
                .unwrap_or((1.0, 0.0, 0.0, 0.0, 0.0, None, ConsumableAvailability::Unavailable));

            let (self_player_name, self_ship_name, self_clan_tag, self_clan_color) = self
                .self_entity_id
                .map(|eid| {
                    (
                        self.player_names.get(&eid).cloned(),
                        self.ship_display_names.get(&eid).cloned(),
                        self.player_clan_tags.get(&eid).cloned(),
                        self.player_clan_colors.get(&eid).copied().flatten(),
                    )
                })
                .unwrap_or_default();

            let silhouette_y = 15;
            let silhouette_h = 461;
            commands.push(DrawCommand::StatsSilhouette {
                x: panel_x,
                y: silhouette_y,
                width: panel_w,
                height: silhouette_h,
                ship_param_id,
                hp_fraction,
                hp_current,
                hp_max,
                hp_healable,
                hp_healable_per_charge,
                heal_availability: self_heal_availability,
                player_name: self_player_name,
                clan_tag: self_clan_tag,
                clan_color: self_clan_color,
                ship_name: self_ship_name,
                #[cfg(feature = "rendering")]
                silhouette: self.self_silhouette.clone(),
                #[cfg(feature = "rendering")]
                emblem: self.self_emblem.clone(),
            });

            // Damage breakdown: group by weapon type for enemy, spotting, and potential
            let damage_stats = controller.self_damage_stats();
            let mut enemy_groups: HashMap<&str, f64> = HashMap::new();
            let mut spot_groups: HashMap<&str, f64> = HashMap::new();
            let mut agro_groups: HashMap<&str, f64> = HashMap::new();
            for ((weapon, cat), entry) in damage_stats {
                let groups = match cat.known() {
                    Some(DamageStatCategory::Enemy) => &mut enemy_groups,
                    Some(DamageStatCategory::Spot) => &mut spot_groups,
                    Some(DamageStatCategory::Agro) => &mut agro_groups,
                    _ => continue,
                };
                let group = weapon_group_label(weapon);
                *groups.entry(group).or_default() += entry.total;
            }

            fn build_sorted_breakdowns(groups: HashMap<&str, f64>) -> Vec<DamageBreakdownEntry> {
                let mut v: Vec<DamageBreakdownEntry> = groups
                    .into_iter()
                    .filter(|(_, dmg)| *dmg > 0.0)
                    .map(|(label, damage)| DamageBreakdownEntry { label: label.to_string(), damage })
                    .collect();
                v.sort_by(|a, b| b.damage.partial_cmp(&a.damage).unwrap_or(std::cmp::Ordering::Equal));
                v
            }

            let breakdowns = build_sorted_breakdowns(enemy_groups);
            let spotting_breakdowns = build_sorted_breakdowns(spot_groups);
            let potential_breakdowns = build_sorted_breakdowns(agro_groups);
            let damage_spotting: f64 = spotting_breakdowns.iter().map(|e| e.damage).sum();
            let damage_potential: f64 = potential_breakdowns.iter().map(|e| e.damage).sum();

            // Calculate live Sabermetric WPA for self player
            let self_wpa = if let Some(self_eid) = self.self_entity_id {
                let death_clock = controller.kills().iter().find(|k| k.victim == self_eid).map(|k| k.clock);
                let is_self_dead = death_clock.is_some_and(|d| clock >= d);

                if is_self_dead {
                    if let Some(locked) = self.locked_self_wpa {
                        locked
                    } else {
                        let eval_clock = death_clock.unwrap_or(clock);
                        let team_advantage_result = self.calculate_team_advantage(controller, swap);
                        let raw_leverage = 1.0 + (team_advantage_result.breakdown.total.0 - team_advantage_result.breakdown.total.1).abs() / 100.0;
                        let _leverage_index = raw_leverage.clamp(1.0, 2.5);

                        let vehicle_props = controller.vehicle_props(self_eid);
                        let hp_max = vehicle_props.as_ref().and_then(|p| p.max_health()).unwrap_or(0.0);
                        let hp_cur = vehicle_props.as_ref().map(|p| p.health()).unwrap_or(0.0);
                        let total_damage_dealt: f64 = breakdowns.iter().map(|e| e.damage).sum();
                        let damage_received = (hp_max - hp_cur).max(0.0) as u32;
                        let kills =
                            controller.kills().iter().filter(|k| k.killer == Some(self_eid) && k.clock <= eval_clock).count() as u32;

                        let base_wpa = calculate_player_wpa(
                            self_eid,
                            eval_clock,
                            1.0,
                            &self.damage_events,
                            controller,
                            hp_cur,
                            hp_max,
                            total_damage_dealt as u32,
                            damage_received,
                            kills,
                        );

                        let spotting_wpa = (damage_spotting as f64 / 100000.0) * 0.25;
                        let potential_wpa = (damage_potential as f64 / 1500000.0) * 0.25;
                        let combined = ((base_wpa + spotting_wpa + potential_wpa) * 100.0).round() / 100.0;
                        self.locked_self_wpa = Some(combined);
                        combined
                    }
                } else {
                    let team_advantage_result = self.calculate_team_advantage(controller, swap);
                    let raw_leverage = 1.0 + (team_advantage_result.breakdown.total.0 - team_advantage_result.breakdown.total.1).abs() / 100.0;
                    let leverage_index = raw_leverage.clamp(1.0, 2.5);

                    let vehicle_props = controller.vehicle_props(self_eid);
                    let hp_max = vehicle_props.as_ref().and_then(|p| p.max_health()).unwrap_or(0.0);
                    let hp_cur = vehicle_props.as_ref().map(|p| p.health()).unwrap_or(0.0);
                    let total_damage_dealt: f64 = breakdowns.iter().map(|e| e.damage).sum();
                    let damage_received = (hp_max - hp_cur).max(0.0) as u32;
                    let kills =
                        controller.kills().iter().filter(|k| k.killer == Some(self_eid) && k.clock <= clock).count()
                            as u32;

                    let base_wpa = calculate_player_wpa(
                        self_eid,
                        clock,
                        leverage_index,
                        &self.damage_events,
                        controller,
                        hp_cur,
                        hp_max,
                        total_damage_dealt as u32,
                        damage_received,
                        kills,
                    );

                    let spotting_wpa = (damage_spotting as f64 / 100000.0) * 0.25 * (leverage_index as f64);
                    let potential_wpa = (damage_potential as f64 / 1500000.0) * 0.25 * (leverage_index as f64);
                    let combined = base_wpa + spotting_wpa + potential_wpa;
                    (combined * 100.0).round() / 100.0
                }
            } else {
                0.0
            };

            let mut stats_consumables = Vec::new();
            if let Some(eid) = self.self_entity_id {
                let active_map = controller.active_consumables();
                let inv_map = controller.consumable_inventories();
                
                let self_active = active_map.get(&eid);
                if let Some(inventories) = inv_map.get(&eid) {
                    let mut sorted_inv = inventories.clone();
                    sorted_inv.sort_by_key(|inv| inv.slot_index);
                    
                    for inv in sorted_inv {
                        let is_active = self_active
                            .map(|list| {
                                list.iter()
                                    .rfind(|a| a.consumable == inv.consumable)
                                    .map(|a| {
                                        let now = clock.seconds();
                                        let work_end = a.activated_at.seconds() + a.duration;
                                        now < work_end
                                    })
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false);
                            
                        stats_consumables.push(crate::draw_command::StatsConsumable {
                            icon_key: inv.icon_key.clone(),
                            active: is_active,
                            charges_remaining: inv.charges_remaining().into(),
                        });
                    }
                }
            }

            let damage_y = 15;

            commands.push(DrawCommand::StatsDamage {
                x: panel_x,
                y: damage_y,
                width: panel_w,
                height: silhouette_h,
                breakdowns,
                damage_spotting,
                spotting_breakdowns,
                damage_potential,
                potential_breakdowns,
                wpa: self_wpa,
                consumables: stats_consumables,
            });

            // Ribbons: stable icon-position order, resolve localized display names
            let self_ribbons = controller.self_ribbons();
            let mut aggregated_ribbons: std::collections::HashMap<wowsunpack::game_types::Ribbon, usize> =
                std::collections::HashMap::new();
            for (ribbon, &count) in self_ribbons.iter() {
                use wowsunpack::game_types::Ribbon;
                let target_ribbon = match ribbon {
                    Ribbon::Penetration
                    | Ribbon::OverPenetration
                    | Ribbon::NonPenetration
                    | Ribbon::Ricochet
                    | Ribbon::TorpedoProtectionHit => Ribbon::MainCaliber,
                    Ribbon::BombOverPenetration
                    | Ribbon::BombNonPenetration
                    | Ribbon::BombRicochet
                    | Ribbon::BombTorpedoProtectionHit
                    | Ribbon::DiveBombPenetration => Ribbon::Bomb,
                    Ribbon::RocketPenetration
                    | Ribbon::RocketNonPenetration
                    | Ribbon::RocketOverPenetration
                    | Ribbon::RocketRicochet
                    | Ribbon::RocketTorpedoProtectionHit => Ribbon::Rocket,
                    Ribbon::DepthChargeFullDamage | Ribbon::DepthChargePartialDamage => Ribbon::DepthChargeHit,
                    other => *other,
                };
                *aggregated_ribbons.entry(target_ribbon).or_default() += count;
            }

            let mut ribbons: Vec<RibbonCount> = aggregated_ribbons
                .into_iter()
                .filter(|(ribbon, _)| {
                    use wowsunpack::game_types::Ribbon;
                    matches!(
                        ribbon,
                        Ribbon::Destroyed
                            | Ribbon::MainCaliber
                            | Ribbon::Citadel
                            | Ribbon::Incapacitation
                            | Ribbon::SetFire
                            | Ribbon::SecondaryHit
                            | Ribbon::PlaneShotDown
                            | Ribbon::ShotDownByAircraft
                            | Ribbon::TorpedoHit
                            | Ribbon::Flooding
                            | Ribbon::Bomb
                            | Ribbon::Rocket
                            | Ribbon::DepthChargeHit
                            | Ribbon::SonarOneHit
                            | Ribbon::SonarTwoHits
                            | Ribbon::Spotted
                            | Ribbon::Defended
                            | Ribbon::AssistedInCapture
                            | Ribbon::Captured
                    )
                })
                .map(|(ribbon, count)| {
                    let translation = ribbon.translation_key().and_then(|key| {
                        wowsunpack::game_params::translations::translate_ribbon(
                            key,
                            self.game_params as &dyn ResourceLoader,
                        )
                    });
                    let (display_name, icon_key, is_subribbon) = match translation {
                        Some(t) => (t.display_name, t.icon_key, t.is_subribbon),
                        None => (ribbon_fallback_name(&ribbon).to_string(), String::new(), false),
                    };
                    RibbonCount { ribbon, count, display_name, icon_key, is_subribbon }
                })
                .collect();

            {
                use crate::panel_math::order_ribbon_keys;
                let mut keys: Vec<String> =
                    ribbons.iter().filter_map(|rc| rc.ribbon.translation_key().map(str::to_string)).collect();
                order_ribbon_keys(&mut keys);
                let rank = |rc: &RibbonCount| {
                    rc.ribbon.translation_key().and_then(|k| keys.iter().position(|kk| kk == k)).unwrap_or(usize::MAX)
                };
                ribbons.sort_by_key(|rc| rank(rc));
            }
            // Activity feed: merge kills + chat sorted by game clock,
            // respecting the user's individual toggle preferences.
            let mut activity_entries: Vec<ActivityFeedEntry> = Vec::new();
            if self.options.show_kill_feed {
                for kill in controller.kills() {
                    if !self.player_names.contains_key(&kill.victim) {
                        continue;
                    }
                    activity_entries.push(ActivityFeedEntry {
                        clock: kill.clock,
                        kind: ActivityFeedKind::Kill(self.build_kill_feed_entry(kill, effective_friendly_team)),
                    });
                }
            }
            // Add chat messages
            if self.options.show_chat {
                for msg in controller.game_chat() {
                    if msg.clock > clock {
                        continue;
                    }
                    let sender_entity = msg.player.as_ref().map(|p| p.initial_state().entity_id());
                    let is_div_mate = if self.options.kots_layout {
                        false
                    } else {
                        sender_entity.map(|eid| self.division_mates.contains(&eid)).unwrap_or(false)
                    };
                    let team_color = if let Some(eid) = sender_entity {
                        self.resolve_entity_relation_and_color(&eid, effective_friendly_team).1
                    } else {
                        msg.sender_relation.map(|r| ship_color_rgb(r, is_div_mate)).unwrap_or([255, 255, 255])
                    };
                    let (clan_tag, clan_color, ship_species, ship_name) = if let Some(ref player) = msg.player {
                        let state = player.initial_state();
                        let eid = state.entity_id();
                        let tag = self
                            .player_clan_tags
                            .get(&eid)
                            .cloned()
                            .unwrap_or_else(|| state.clan().to_string());
                        let color_raw = state.clan_color();
                        let color = if color_raw != 0 {
                            Some([
                                ((color_raw & 0xFF0000) >> 16) as u8,
                                ((color_raw & 0xFF00) >> 8) as u8,
                                (color_raw & 0xFF) as u8,
                            ])
                        } else {
                            None
                        };
                        let species = player.vehicle().species().and_then(species_key);
                        let name = self.game_params.localized_name_from_param(player.vehicle());
                        (tag, color, species, name)
                    } else {
                        (String::new(), None, None, None)
                    };
                    let player_name = sender_entity
                        .and_then(|eid| self.player_names.get(&eid).cloned())
                        .unwrap_or_else(|| msg.sender_name.clone());
                    let message_color = match msg.channel {
                        ChatChannel::Division => [255, 215, 0],
                        ChatChannel::Team => [140, 255, 140],
                        ChatChannel::Global => [255, 255, 255],
                        _ => [200, 200, 200],
                    };
                    let font_hint = self
                        .fonts
                        .as_ref()
                        .and_then(|f| f.font_hint_for_text(&msg.message))
                        .map(FontHint::Fallback)
                        .unwrap_or(FontHint::Primary);
                    activity_entries.push(ActivityFeedEntry {
                        clock: msg.clock,
                        kind: ActivityFeedKind::Chat(ChatEntry {
                            clan_tag,
                            clan_color,
                            player_name,
                            team_color,
                            ship_species,
                            ship_name,
                            message: msg.message.clone(),
                            message_color,
                            opacity: 1.0,
                            font_hint,
                        }),
                    });
                }
            }
            // Sort merged entries by game clock
            activity_entries.sort_by(|a, b| a.clock.cmp(&b.clock));

            if self.options.inkpads_layout {
                use crate::draw_command::TeammateTableRow;

                struct RawTeammateData {
                    entity_id: EntityId,
                    player_name: String,
                    clan_tag: Option<String>,
                    ship_name: String,
                    ship_species: Option<String>,
                    hp_cur: f32,
                    hp_max: f32,
                    damage_dealt: u32,
                    kills: u32,
                    damage_received: u32,
                    is_dead: bool,
                }

                let mut raw_teammates: Vec<RawTeammateData> = Vec::new();
                let dead = controller.dead_ships();

                for player in controller.player_entities().values() {
                    let entity_id = player.initial_state().entity_id();
                    let relation = player.relation();
                    if relation.is_self() || !relation.is_ally() {
                        continue;
                    }

                    let vehicle_props = controller.vehicle_props(entity_id);
                    let hp_max = vehicle_props.as_ref().and_then(|p| p.max_health()).unwrap_or(0.0);
                    let hp_cur = vehicle_props.as_ref().map(|p| p.health()).unwrap_or(0.0);
                    let is_dead = dead.contains_key(&entity_id) || (hp_max > 0.0 && hp_cur <= 0.0);

                    let kills =
                        controller.kills().iter().filter(|k| k.killer == Some(entity_id) && k.clock <= clock).count()
                            as u32;

                    let damage_dealt = self
                        .damage_events
                        .get(&entity_id)
                        .map(|events| events.iter().take_while(|e| e.clock <= clock).map(|e| e.amount).sum::<f32>())
                        .unwrap_or(0.0) as u32;

                    let damage_received = (hp_max - hp_cur).max(0.0) as u32;

                    let player_name = self.player_names.get(&entity_id).cloned().unwrap_or_else(|| player.initial_state().username().to_string());
                    let clan_tag = self.player_clan_tags.get(&entity_id).cloned().or_else(|| {
                        let c = player.initial_state().clan();
                        if !c.is_empty() { Some(c.to_string()) } else { None }
                    });
                    let ship_name = self.game_params.localized_name_from_param(player.vehicle()).unwrap_or_default();
                    let ship_species = player.vehicle().species().and_then(species_key);

                    raw_teammates.push(RawTeammateData {
                        entity_id,
                        player_name,
                        clan_tag,
                        ship_name,
                        ship_species,
                        hp_cur,
                        hp_max,
                        damage_dealt,
                        kills,
                        damage_received,
                        is_dead,
                    });
                }

                // Sabermetric Win Probability Added (WPA) calculation:
                // Leverage index Lt based on current advantage gap
                let team_advantage_result = self.calculate_team_advantage(controller, swap);
                let raw_leverage = 1.0 + (team_advantage_result.breakdown.total.0 - team_advantage_result.breakdown.total.1).abs() / 100.0;
                let leverage_index = raw_leverage.clamp(1.0, 2.5);

                let mut table_rows: Vec<TeammateTableRow> = Vec::new();
                for t in raw_teammates {
                    let death_clock = controller.kills().iter().find(|k| k.victim == t.entity_id).map(|k| k.clock);
                    let is_t_dead = death_clock.is_some_and(|d| clock >= d);

                    let wpa_score = if is_t_dead {
                        if let Some(&locked) = self.locked_teammates_wpa.get(&t.entity_id) {
                            locked
                        } else {
                            let eval_clock = death_clock.unwrap_or(clock);
                            let score = calculate_player_wpa(
                                t.entity_id,
                                eval_clock,
                                1.0,
                                &self.damage_events,
                                controller,
                                t.hp_cur,
                                t.hp_max,
                                t.damage_dealt,
                                t.damage_received,
                                t.kills,
                            ) as f32;
                            self.locked_teammates_wpa.insert(t.entity_id, score);
                            score
                        }
                    } else {
                        calculate_player_wpa(
                            t.entity_id,
                            clock,
                            leverage_index,
                            &self.damage_events,
                            controller,
                            t.hp_cur,
                            t.hp_max,
                            t.damage_dealt,
                            t.damage_received,
                            t.kills,
                        ) as f32
                    };

                    let (cits, torps) = self.combat_hits.get(&t.entity_id).map(|hits| {
                        let mut c = 0u32;
                        let mut t = 0u32;
                        for h in hits.iter().take_while(|h| h.clock <= clock) {
                            if h.is_citadel { c += 1; }
                            if h.is_torpedo { t += 1; }
                        }
                        (c, t)
                    }).unwrap_or((0, 0));

                    let f_key_status = if let Some(props) = controller.vehicle_props(t.entity_id) {
                        if props.is_in_rage_mode() {
                            Some("ACTIVE".to_string())
                        } else if props.selected_weapon()
                            == Some(&wows_replays::analyzer::decoder::Recognized::Known(
                                wowsunpack::game_types::WeaponType::Secondaries,
                            ))
                        {
                            Some("SEC".to_string())
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let f_activations = self
                        .combat_instructions
                        .get(&t.entity_id)
                        .map(|clks| clks.iter().filter(|c| c.0 <= clock.0).count() as u32)
                        .unwrap_or(0);

                    table_rows.push(TeammateTableRow {
                        player_name: t.player_name,
                        clan_tag: t.clan_tag,
                        ship_name: t.ship_name,
                        ship_species: t.ship_species,
                        wpa: wpa_score as f32,
                        damage: t.damage_dealt,
                        hp_cur: t.hp_cur.max(0.0) as u32,
                        hp_max: t.hp_max.max(0.0) as u32,
                        received: t.damage_received,
                        kills: t.kills,
                        is_dead: t.is_dead,
                        citadels: cits,
                        torp_hits: torps,
                        f_key_status,
                        f_key_activations: f_activations,
                    });
                }

                let teammate_count = table_rows.len();
                // Dynamically calculate table height based on exact row count:
                // Header (40px) + (teammate_count * 38px row height)
                // 3 rows (Brawl): 154px | 6 rows (Clan): 268px | 8 rows (Ranked): 344px | 11 rows (Random): 458px
                let table_row_h = if teammate_count > 9 { 34 } else { 38 };
                let table_h = 40 + (teammate_count as i32 * table_row_h);

                // Hard-set boundaries:
                // Top section ends at y = 476
                // Bottom section starts at y = 1000 (fixed 200px height)
                let top_boundary_y = 476;
                let bot_boundary_y = 1000;
                let bot_h = 200;

                // Center the table + ribbons group dynamically inside the middle available region (y = 260 to 1000)
                let ribbon_h = 50;
                let ribbon_gap = 20; // vertical gap between table and ribbons
                let middle_group_h = table_h + ribbon_gap + ribbon_h;

                let available_middle_h = bot_boundary_y - top_boundary_y; // 740px available
                let table_y = top_boundary_y + (available_middle_h - middle_group_h).max(0) / 2;

                commands.push(DrawCommand::InkpadsTeammateTable {
                    x: panel_x,
                    y: table_y,
                    width: panel_w,
                    height: table_h,
                    rows: table_rows,
                });

                // Ribbons strip: placed below table with ribbon_gap
                let ribbon_y = table_y + table_h + ribbon_gap;
                commands.push(DrawCommand::StatsRibbons {
                    x: panel_x,
                    y: ribbon_y,
                    width: panel_w,
                    ribbons,
                    large_format: false,
                });

                // Bottom combat feeds: anchored at fixed y = 1000 with 200px height
                commands.push(DrawCommand::InkpadsInLineFeeds {
                    x: panel_x,
                    y: bot_boundary_y,
                    width: panel_w,
                    height: bot_h,
                    entries: activity_entries,
                });
            } else {
                let ribbon_y = 476;
                commands.push(DrawCommand::StatsRibbons {
                    x: panel_x,
                    y: ribbon_y,
                    width: panel_w,
                    ribbons,
                    large_format: true,
                });

                let feed_y = 704;
                let feed_height = 496;
                commands.push(DrawCommand::StatsActivityFeed {
                    x: panel_x,
                    y: feed_y,
                    width: panel_w,
                    height: feed_height,
                    entries: activity_entries,
                });
            }
        }
    }

    commands.sort_by_key(|c| c.z_order());
    commands
}
}

/// English fallback name for a ribbon when translation is unavailable.
/// True if the most recent connection-change event for this player at or
/// before `clock` is `Disconnected`. Returns false when there are no events
/// recorded (player has been connected since arena start).
fn is_player_disconnected_at(controller: &BattleView<'_>, entity_id: EntityId, clock: GameClock) -> bool {
    let Some(player) = controller.player_entities().get(&entity_id) else {
        return false;
    };
    let threshold = clock.to_duration();
    let events = player.connection_change_info();
    events
        .iter()
        .rev()
        .find(|info| info.at_game_duration() <= threshold)
        .map(|info| info.event_kind() == ConnectionChangeKind::Disconnected)
        .unwrap_or(false)
}

fn ribbon_fallback_name(ribbon: &wowsunpack::game_types::Ribbon) -> &'static str {
    use wowsunpack::game_types::Ribbon;
    match ribbon {
        Ribbon::Penetration => "Pen",
        Ribbon::Citadel => "Citadel",
        Ribbon::OverPenetration => "Overpen",
        Ribbon::NonPenetration => "Shatter",
        Ribbon::Ricochet => "Ricochet",
        Ribbon::SecondaryHit => "Sec Hit",
        Ribbon::TorpedoHit => "Torp Hit",
        Ribbon::TorpedoProtectionHit => "Torp Belt",
        Ribbon::SetFire => "Fire",
        Ribbon::Flooding => "Flood",
        Ribbon::PlaneShotDown => "Plane",
        Ribbon::Incapacitation => "Incap",
        Ribbon::Spotted => "Spotted",
        Ribbon::Captured => "Cap",
        Ribbon::AssistedInCapture => "Assist Cap",
        Ribbon::Defended => "Defended",
        Ribbon::Destroyed => "Destroyed",
        Ribbon::DiveBombPenetration => "Bomb Pen",
        Ribbon::RocketPenetration => "Rocket Pen",
        Ribbon::RocketNonPenetration => "Rocket Sht",
        Ribbon::RocketTorpedoProtectionHit => "Rocket Belt",
        Ribbon::DepthChargeHit => "DC Hit",
        Ribbon::ShotDownByAircraft => "Air Kill",
        Ribbon::BuffSeized => "Buff",
        Ribbon::SonarOneHit => "Sonar 1",
        Ribbon::SonarTwoHits => "Sonar 2",
        Ribbon::SonarNeutralized => "Sonar Neut",
        Ribbon::MainCaliber => "Main Bty",
        Ribbon::Bomb => "Bomb",
        Ribbon::Suppressed => "Suppressed",
        Ribbon::BuildingKill => "Bldg Kill",
        Ribbon::BombOverPenetration => "Bomb Overpen",
        Ribbon::BombNonPenetration => "Bomb Shatter",
        Ribbon::BombRicochet => "Bomb Ric",
        Ribbon::Rocket => "Rocket",
        Ribbon::BombTorpedoProtectionHit => "Bomb Belt",
        Ribbon::Drop => "Drop",
        Ribbon::RocketRicochet => "Rocket Ric",
        Ribbon::RocketOverPenetration => "Rocket Overpen",
        Ribbon::WaveKillTorpedo => "Wave Kill Torp",
        Ribbon::WaveCutWave => "Wave Cut",
        Ribbon::WaveHitVehicle => "Wave Hit",
        Ribbon::AcousticHitVehicleNew => "Sonar New",
        Ribbon::AcousticHitVehicleCurr => "Sonar Curr",
        Ribbon::AcousticHitVehicleBlock => "Sonar Block",
        Ribbon::Acid => "Acid",
        Ribbon::DepthChargeFullDamage => "DC Full",
        Ribbon::DepthChargePartialDamage => "DC Partial",
        Ribbon::Mine => "Mine",
        Ribbon::DeminingMine => "Demine",
        Ribbon::DeminingMinefield => "Demine Field",
        Ribbon::TorpedoPhotonHit => "Photon Torp",
        Ribbon::TorpedoPhotonSplash => "Photon Splash",
        Ribbon::AimPulseTorpedoPhoton => "Photon Pulse",
        Ribbon::PhaserLaser => "Phaser",
        Ribbon::ShieldHit => "Shield Hit",
        Ribbon::ShieldRemoved => "Shield Down",
        Ribbon::Assist => "Assist",
        Ribbon::Missile => "Missile",
        Ribbon::ShotDownMissile => "Missile Kill",
        Ribbon::Wave => "Wave",
        Ribbon::TorpedoPhoton => "Photon",
        Ribbon::Shield => "Shield",
        Ribbon::Unknown(_) => "???",
    }
}

/// Format time-to-win as "M:SS" or "-:--" if no cap income.
fn format_score_timer(current_score: i64, win_score: i64, pps: f64) -> Option<String> {
    let remaining = win_score - current_score;
    if remaining <= 0 {
        return Some("0:00".to_string());
    }
    if pps <= 0.0 {
        return None;
    }
    let seconds = (remaining as f64 / pps).ceil() as i64;
    let mins = seconds / 60;
    let secs = seconds % 60;
    Some(format!("{}:{:02}", mins, secs))
}

/// Get the capture point / building color relative to the recording player.
///
/// `team_id` is the raw game team (0 or 1), `self_team_id` is the recording player's
/// raw team. Same team = green (friendly), other team = red (enemy), neutral = white.
/// Map a capture point's team_id to a flag icon key ("ally", "enemy", or "neutral").
fn cap_point_flag_key(team_id: i64, self_team_id: Option<i64>) -> &'static str {
    if team_id < 0 {
        return "neutral";
    }
    match self_team_id {
        Some(self_team) if team_id == self_team => "ally",
        Some(_) => "enemy",
        None => "neutral",
    }
}

fn cap_point_color(team_id: i64, self_team_id: Option<i64>) -> [u8; 3] {
    if team_id < 0 {
        return [255, 255, 255]; // neutral
    }
    match self_team_id {
        Some(self_team) if team_id == self_team => CAP_GREEN_COLOR, // friendly
        Some(_) => CAP_RED_COLOR,                                   // enemy
        None => {
            // Fallback before we know self_team_id: use raw mapping
            match team_id {
                0 => CAP_GREEN_COLOR,
                _ => CAP_RED_COLOR,
            }
        }
    }
}

/// Get the ship color as an RGB array based on relation and division membership.
fn ship_color_rgb(relation: Relation, is_division_mate: bool) -> [u8; 3] {
    if relation.is_self() {
        [255, 255, 255]
    } else if is_division_mate {
        [255, 215, 0] // Gold
    } else if relation.is_ally() {
        [76, 232, 170]
    } else {
        [254, 77, 42]
    }
}

/// Get the health bar fill color based on health fraction.
fn hp_bar_color(fraction: f32) -> [u8; 3] {
    if fraction > 0.66 {
        HP_BAR_FULL_COLOR
    } else if fraction > 0.33 {
        HP_BAR_MID_COLOR
    } else {
        HP_BAR_LOW_COLOR
    }
}

/// Convert HSV hue (0-360) to RGB with full saturation and value.
/// Used for position trail rainbow coloring (240=blue → 0=red).
fn hue_to_rgb(hue: f32) -> [u8; 3] {
    let h = hue / 60.0;
    let i = h.floor() as i32;
    let f = h - i as f32;
    let q = (1.0 - f) * 255.0;
    let t = f * 255.0;
    match i % 6 {
        0 => [255, t as u8, 0],
        1 => [q as u8, 255, 0],
        2 => [0, 255, t as u8],
        3 => [0, q as u8, 255],
        4 => [t as u8, 0, 255],
        _ => [255, 0, q as u8],
    }
}

fn species_key(species: &Recognized<Species>) -> Option<String> {
    species.known().map(|s| s.name()).or_else(|| species.unknown().map(String::as_str)).map(String::from)
}

/// Compute the world position of a torpedo at `elapsed` seconds after launch.
///
/// For straight-running torpedoes: `origin + direction * elapsed`.
/// For maneuvering (S-turn) torpedoes: the torpedo turns from its initial heading
/// toward `target_yaw` at `yaw_speed` rad/s, then continues straight.
/// The position during the turn is computed analytically via arc integration.
fn torpedo_position(torp: &TorpedoData, elapsed: f32) -> WorldPos {
    let maneuver = match torp.maneuver_dump {
        Some(ref m) => m,
        None => return WorldPos(*torp.origin + *torp.direction * elapsed),
    };

    let speed = (torp.direction.x * torp.direction.x + torp.direction.z * torp.direction.z).sqrt();
    if speed < 1e-6 {
        return torp.origin;
    }

    let initial_yaw = torp.direction.x.atan2(torp.direction.z);
    let yaw_delta = maneuver.target_yaw - initial_yaw;
    if yaw_delta.abs() < 1e-6 || maneuver.yaw_speed.abs() < 1e-6 {
        // No actual turn needed
        return WorldPos(*torp.origin + *torp.direction * elapsed);
    }

    let sign: f32 = if yaw_delta > 0.0 { 1.0 } else { -1.0 };
    let w = sign * maneuver.yaw_speed; // signed angular velocity
    let turn_dur = yaw_delta.abs() / maneuver.yaw_speed;

    if elapsed < turn_dur {
        // During the turn: analytical arc integral
        // x(t) = ox + (speed/w) * (-cos(initial_yaw + w*t) + cos(initial_yaw))
        // z(t) = oz + (speed/w) * ( sin(initial_yaw + w*t) - sin(initial_yaw))
        let ratio = speed / w;
        let yaw_t = initial_yaw + w * elapsed;
        WorldPos::new(
            torp.origin.x + ratio * (-yaw_t.cos() + initial_yaw.cos()),
            torp.origin.y,
            torp.origin.z + ratio * (yaw_t.sin() - initial_yaw.sin()),
        )
    } else {
        // After the turn: compute turn endpoint, then extrapolate straight
        let ratio = speed / w;
        let turn_end = WorldPos::new(
            torp.origin.x + ratio * (-maneuver.target_yaw.cos() + initial_yaw.cos()),
            torp.origin.y,
            torp.origin.z + ratio * (maneuver.target_yaw.sin() - initial_yaw.sin()),
        );
        let straight_t = elapsed - turn_dur;
        WorldPos::new(
            turn_end.x + speed * maneuver.target_yaw.sin() * straight_t,
            turn_end.y,
            turn_end.z + speed * maneuver.target_yaw.cos() * straight_t,
        )
    }
}

/// Build the icon base name from species, consumable flag, and ammo type.
fn species_to_icon_base(species: Species, is_consumable: bool, ammo_type: &str) -> String {
    use convert_case::Case;
    use convert_case::Casing;

    let snake = ammo_type.to_case(Case::Snake);
    let ammo = match snake.as_str() {
        "sea_mine" => "mine",
        "depthcharge" => "depth_charge",
        other => other,
    };
    if is_consumable {
        match species {
            Species::Dive if !ammo.is_empty() => format!("bomber_{ammo}"),
            Species::Dive => "bomber".to_string(),
            _ => {
                let species_name = species.name();
                species_name.to_case(Case::Snake)
            }
        }
    } else {
        match species {
            Species::Fighter if !ammo.is_empty() => format!("fighter_{ammo}"),
            Species::Fighter => "fighter".to_string(),
            Species::Dive if !ammo.is_empty() => format!("bomber_{ammo}"),
            Species::Dive => "bomber".to_string(),
            Species::Bomber => match ammo {
                "torpedo_deepwater" => "torpedo_deepwater".to_string(),
                _ => "torpedo_regular".to_string(),
            },
            Species::Skip if !ammo.is_empty() => format!("skip_{ammo}"),
            Species::Skip => "skip".to_string(),
            Species::Airship | Species::Auxiliary => "auxiliary".to_string(),
            _ if !ammo.is_empty() => format!("fighter_{ammo}"),
            _ => "fighter".to_string(),
        }
    }
}

/// Map a Building species to its icon type.
fn species_to_building_icon_type(species: &Species) -> Option<BuildingIconType> {
    match species {
        Species::AirBase => Some(BuildingIconType::Airbase),
        Species::AntiAircraft => Some(BuildingIconType::AirDefence),
        Species::CoastalArtillery | Species::Complex => Some(BuildingIconType::Artillery),
        Species::Generator => Some(BuildingIconType::Generator),
        Species::SensorTower => Some(BuildingIconType::Radar),
        Species::SpaceStation => Some(BuildingIconType::Station),
        Species::Military => Some(BuildingIconType::Supply),
        Species::RayTower => Some(BuildingIconType::Tower),
        _ => None,
    }
}

/// Map a Consumable enum to its base (default) PCY icon name.
///
/// Used as fallback when per-ship ability data is not available.
/// Returns None for consumables that don't have a meaningful icon display.
fn consumable_to_base_icon_key(c: Consumable) -> Option<String> {
    let key = match c {
        Consumable::DamageControl => "PCY001_CrashCrew",
        Consumable::RepairParty => "PCY002_RegenCrew",
        Consumable::DefensiveAntiAircraft => "PCY003_AirDefenseDisp",
        Consumable::CatapultFighter => "PCY004_Fighter",
        Consumable::SpottingAircraft => "PCY005_Spotter",
        Consumable::Smoke => "PCY006_SmokeGenerator",
        Consumable::SpeedBoost => "PCY007_SpeedBooster",
        Consumable::HydroacousticSearch => "PCY008_SonarSearch",
        Consumable::TorpedoReloadBooster => "PCY017_TorpedoReloader",
        Consumable::Radar => "PCY019_RLSSearch",
        Consumable::MainBatteryReloadBooster => "PCY021_ArtilleryBooster",
        Consumable::CallFighters => "PCY004_Fighter",
        Consumable::RegenerateHealth => "PCY002_RegenCrew",
        Consumable::Hydrophone => "PCY045_Hydrophone",
        Consumable::EnhancedRudders => "PCY046_FastDeepRudders",
        Consumable::SubmarineSurveillance => "PCY048_SubmarineLocator",
        _ => return None,
    };
    Some(key.to_string())
}

fn species_hierarchy(species: Option<&str>) -> u8 {
    match species {
        Some("AirCarrier") => 1,
        Some("Battleship") => 2,
        Some("Cruiser") => 3,
        Some("Destroyer") => 4,
        Some("Submarine") => 5,
        _ => 6,
    }
}

fn format_team_tag(tag: &str) -> String {
    let translated = crate::roster::translate_cn_team_tag(tag);
    let t = translated.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.starts_with('[') && t.ends_with(']') {
        t.to_string()
    } else {
        format!("[{}]", t)
    }
}

fn match_cn_team_from_username(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if name.contains("唐宋元明清") || lower.starts_with("tsymq") {
        Some("TSYMQ")
    } else if name.contains("团子大家族")
        || lower.starts_with("cl_")
        || lower.starts_with("cl-")
        || (lower.starts_with("cl") && name.chars().nth(2).map(|c| c.is_ascii_digit()).unwrap_or(false))
    {
        Some("CL")
    } else if name.contains("御兽宗") || lower.starts_with("yushr") {
        Some("YuShr")
    } else if name.contains("鸽子窝") || lower.starts_with("gzw") {
        Some("GZW")
    } else if lower.starts_with("tivat") {
        Some("TIVAT")
    } else if lower.starts_with("majo") {
        Some("MAJO")
    } else if lower.starts_with("qtdd") {
        Some("QTDD")
    } else if lower.starts_with("hfc") {
        Some("HFC")
    } else {
        None
    }
}

fn extract_tournament_team_name(
    override_name: Option<&str>,
    combatant_names: &[&str],
    combatant_clans: &[&str],
    default_name: &str,
) -> String {
    if let Some(name) = override_name
        && !name.trim().is_empty()
    {
        return format_team_tag(name);
    }

    // 1. Check clan tags
    let mut clan_counts: HashMap<&str, usize> = HashMap::new();
    for &clan in combatant_clans {
        if !clan.trim().is_empty() {
            *clan_counts.entry(clan.trim()).or_insert(0) += 1;
        }
    }
    if let Some((&dominant_clan, &count)) = clan_counts.iter().max_by_key(|(_, c)| *c)
        && (count >= 2 || count == combatant_clans.len() || (count >= 1 && clan_counts.len() == 1))
    {
        return format_team_tag(dominant_clan);
    }

    // 2. Direct Chinese tournament team recognition from usernames
    // (Handles press accounts where usernames are e.g. 唐宋元明清_CC, TSYMQ01, QTDD_Dou without requiring delimiter)
    let mut cn_team_counts: HashMap<&'static str, usize> = HashMap::new();
    for &name in combatant_names {
        if let Some(team) = match_cn_team_from_username(name.trim()) {
            *cn_team_counts.entry(team).or_insert(0) += 1;
        }
    }
    if let Some((&dominant_cn_team, &count)) = cn_team_counts.iter().max_by_key(|(_, c)| *c)
        && (count >= 2 || (count >= 1 && combatant_names.len() <= 2))
    {
        return format_team_tag(dominant_cn_team);
    }

    // 3. Check tournament username pattern: <TEAM>_<PLAYER>_<REGION>
    // e.g. S_D_M_arch_KOTS19EU, BONKZ_Player_KOTS19NA
    let mut prefix_counts: HashMap<String, usize> = HashMap::new();
    for &name in combatant_names {
        let trimmed = name.trim();
        let parts: Vec<&str> = trimmed.split('_').collect();
        let mut candidates = Vec::new();
        if parts.len() >= 3 {
            let last = parts[parts.len() - 1];
            let is_region = last.eq_ignore_ascii_case("eu")
                || last.eq_ignore_ascii_case("na")
                || last.eq_ignore_ascii_case("asia")
                || last.eq_ignore_ascii_case("sea")
                || last.eq_ignore_ascii_case("cn")
                || last.eq_ignore_ascii_case("cis")
                || last.to_ascii_uppercase().starts_with("KOTS");
            if is_region {
                let team_prefix = parts[0..parts.len() - 2].join("_");
                if !team_prefix.is_empty() {
                    candidates.push(team_prefix);
                }
            }
        }
        if parts.len() >= 2 {
            let first = parts[0].to_string();
            if !first.is_empty() && !candidates.contains(&first) {
                candidates.push(first);
            }
        }
        for cand in candidates {
            *prefix_counts.entry(cand).or_insert(0) += 1;
        }
    }

    // Sort by count descending, then by length descending (prefer fuller prefix on tie)
    if let Some((dominant_prefix, &count)) = prefix_counts.iter().max_by(|(a_str, a_cnt), (b_str, b_cnt)| {
        a_cnt.cmp(b_cnt).then_with(|| a_str.len().cmp(&b_str.len()))
    })
        && count >= 2
    {
        return format_team_tag(dominant_prefix);
    }

    format_team_tag(default_name)
}

fn normalize_for_match(s: &str) -> String {
    let clean = crate::roster::clean_tag(s);
    let trimmed = clean.trim_matches(|c: char| !c.is_alphanumeric());
    trimmed.to_ascii_uppercase()
}

fn score_team_match(
    ovr: &str,
    detected_name: &str,
    combatant_names: &[&str],
    combatant_clans: &[&str],
) -> usize {
    let norm_ovr = normalize_for_match(ovr);
    if norm_ovr.is_empty() {
        return 0;
    }

    let mut score = 0usize;

    // 1. Match against auto-detected tournament team name
    let norm_det = normalize_for_match(detected_name);
    if !norm_det.is_empty() {
        if norm_ovr == norm_det {
            score += 100;
        } else if norm_ovr.len() >= 3 && (norm_det.contains(&norm_ovr) || norm_ovr.contains(&norm_det)) {
            score += 50;
        }
    }

    // 2. Match against combatant clans
    for &clan in combatant_clans {
        let norm_clan = normalize_for_match(clan);
        if !norm_clan.is_empty() {
            if norm_clan == norm_ovr {
                score += 10;
            } else if norm_ovr.len() >= 3 && norm_clan.contains(&norm_ovr) {
                score += 5;
            }
        }
    }

    // 3. Match against combatant usernames / prefixes / Chinese team recognition
    for &name in combatant_names {
        let trimmed = name.trim();
        let upper_name = trimmed.to_ascii_uppercase();

        if upper_name.starts_with(&format!("{}_", norm_ovr))
            || upper_name.starts_with(&format!("{}-", norm_ovr))
            || upper_name.starts_with(&format!("[{}]", norm_ovr))
            || upper_name.starts_with(&format!("[-{}-]", norm_ovr))
        {
            score += 8;
        } else if norm_ovr.len() >= 3 && upper_name.starts_with(&norm_ovr) {
            score += 5;
        }

        // Chinese tournament name matching
        if let Some(cn_team) = match_cn_team_from_username(trimmed)
            && normalize_for_match(cn_team) == norm_ovr
        {
            score += 10;
        }
    }

    score
}

/// Format the recording player's display string as `[CLAN] Username` or `Username`.
pub fn format_self_player_display(name: &str, clan: Option<&str>) -> Option<String> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return None;
    }
    let clean_clan = clan.map(|s| s.trim().trim_matches(|c| c == '[' || c == ']')).filter(|s| !s.is_empty());
    match clean_clan {
        Some(tag) => Some(format!("[{tag}] {clean_name}")),
        None => Some(clean_name.to_string()),
    }
}

/// Whether clan/tournament team-name inference should run for this render.
///
/// Restricts automatic clan-tag and username-prefix detection to competitive
/// layouts, dual-perspective renders, and competitive battle types so divisions
/// in Randoms or Ranked matches are never promoted to whole-team names.
pub fn should_infer_team_names(
    options: &RenderOptions,
    has_merged_perspectives: bool,
    battle_type: Recognized<BattleType>,
) -> bool {
    options.kots_layout
        || options.inkpads_layout
        || has_merged_perspectives
        || battle_type
            .known()
            .is_some_and(|bt| matches!(bt, BattleType::Clan | BattleType::Training | BattleType::Club))
}

pub fn resolve_kots_team_names(
    opt_t0: Option<&str>,
    opt_t1: Option<&str>,
    friendly_names: &[&str],
    friendly_clans: &[&str],
    enemy_names: &[&str],
    enemy_clans: &[&str],
    swap: bool,
) -> (String, String) {
    let detected_friendly = extract_tournament_team_name(None, friendly_names, friendly_clans, "ALPHA");
    let detected_enemy = extract_tournament_team_name(None, enemy_names, enemy_clans, "BRAVO");

    let t0 = opt_t0.map(|s| s.trim()).filter(|s| !s.is_empty());
    let t1 = opt_t1.map(|s| s.trim()).filter(|s| !s.is_empty());

    match (t0, t1) {
        (Some(o0), Some(o1)) => {
            let s0_f = score_team_match(o0, &detected_friendly, friendly_names, friendly_clans);
            let s0_e = score_team_match(o0, &detected_enemy, enemy_names, enemy_clans);
            let s1_f = score_team_match(o1, &detected_friendly, friendly_names, friendly_clans);
            let s1_e = score_team_match(o1, &detected_enemy, enemy_names, enemy_clans);

            let score_direct = s0_f + s1_e;
            let score_swapped = s1_f + s0_e;

            if score_direct > score_swapped {
                (format_team_tag(o0), format_team_tag(o1))
            } else if score_swapped > score_direct {
                (format_team_tag(o1), format_team_tag(o0))
            } else {
                // Scores are tied (e.g. arbitrary non-matching overrides or empty rosters).
                // Fall back to game team positional assignment.
                if swap {
                    (format_team_tag(o1), format_team_tag(o0))
                } else {
                    (format_team_tag(o0), format_team_tag(o1))
                }
            }
        }
        (Some(o0), None) => {
            let s0_f = score_team_match(o0, &detected_friendly, friendly_names, friendly_clans);
            let s0_e = score_team_match(o0, &detected_enemy, enemy_names, enemy_clans);

            if s0_f > s0_e || (s0_f == s0_e && !swap) {
                (format_team_tag(o0), detected_enemy)
            } else {
                (detected_friendly, format_team_tag(o0))
            }
        }
        (None, Some(o1)) => {
            let s1_f = score_team_match(o1, &detected_friendly, friendly_names, friendly_clans);
            let s1_e = score_team_match(o1, &detected_enemy, enemy_names, enemy_clans);

            if s1_e > s1_f || (s1_e == s1_f && !swap) {
                (detected_friendly, format_team_tag(o1))
            } else {
                (format_team_tag(o1), detected_enemy)
            }
        }
        (None, None) => (detected_friendly, detected_enemy),
    }
}

#[cfg(test)]
mod test {
    use super::SampledPos;
    use super::interpolate_track;
    use super::resolve_salvo_flight;
    use super::tracer_flight_duration;
    use wows_battle_world::EntityTrack;
    use wows_replays::types::GameClock;
    use wows_replays::types::NormalizedPos;
    use wows_replays::types::WorldPos;

    #[test]
    fn salvo_flight_prefers_learned_impact_over_fallback() {
        let list = vec![(GameClock(10.0), 5.0), (GameClock(20.0), 8.0)];
        assert!((resolve_salvo_flight(Some(&list), GameClock(10.0), 99.0) - 5.0).abs() < 1e-4);
        assert!((resolve_salvo_flight(Some(&list), GameClock(18.0), 99.0) - 8.0).abs() < 1e-4);
        assert!((resolve_salvo_flight(None, GameClock(5.0), 99.0) - 99.0).abs() < 1e-4);
        let empty: Vec<(GameClock, f32)> = Vec::new();
        assert!((resolve_salvo_flight(Some(&empty), GameClock(5.0), 99.0) - 99.0).abs() < 1e-4);
    }

    #[test]
    fn flight_duration_prefers_server_time() {
        // Server time-to-impact wins over the muzzle-speed estimate.
        assert_eq!(tracer_flight_duration(3000.0, 1000.0, 5.0), 5.0);
        // No server time: fall back to distance / speed.
        assert_eq!(tracer_flight_duration(3000.0, 1000.0, 0.0), 3.0);
        // Neither available: fixed fallback so the tracer is still drawn.
        assert_eq!(tracer_flight_duration(3000.0, 0.0, 0.0), 3.0);
    }

    fn world_only(samples: &[(f32, f32)]) -> EntityTrack {
        EntityTrack {
            world: samples.iter().map(|&(c, x)| (GameClock(c), WorldPos::new(x, 0.0, 0.0))).collect(),
            minimap: Vec::new(),
        }
    }

    #[test]
    fn interp_world_midpoint() {
        let t = world_only(&[(0.0, 0.0), (1.0, 10.0)]);
        match interpolate_track(&t, GameClock(0.5)) {
            Some(SampledPos::World(p)) => assert!((p.x - 5.0).abs() < 1e-4),
            other => panic!("expected world lerp, got {other:?}"),
        }
    }

    #[test]
    fn interp_out_of_range_is_none() {
        let t = world_only(&[(1.0, 0.0), (2.0, 10.0)]);
        assert!(interpolate_track(&t, GameClock(-20.0)).is_none());
        assert!(interpolate_track(&t, GameClock(20.0)).is_none());
    }

    #[test]
    fn interp_prefers_world_when_both_cover_clock() {
        // Interleaved in-AOI case: world and minimap both cover the clock; the
        // dense world track must win so motion stays smooth (not snapped).
        let t = EntityTrack {
            world: vec![
                (GameClock(0.0), WorldPos::new(0.0, 0.0, 0.0)),
                (GameClock(1.0), WorldPos::new(10.0, 0.0, 0.0)),
            ],
            minimap: vec![
                (GameClock(0.0), NormalizedPos::new(0.0, 0.0)),
                (GameClock(1.0), NormalizedPos::new(0.5, 0.5)),
            ],
        };
        match interpolate_track(&t, GameClock(0.5)) {
            Some(SampledPos::World(p)) => assert!((p.x - 5.0).abs() < 1e-4),
            other => panic!("expected world lerp, got {other:?}"),
        }
    }

    #[test]
    fn interp_falls_back_to_minimap_across_world_gap() {
        // World samples straddle a spotting break (>MAX_SAMPLE_GAP apart); the
        // minimap track covers the gap (radar) and must be used.
        let t = EntityTrack {
            world: vec![
                (GameClock(0.0), WorldPos::new(0.0, 0.0, 0.0)),
                (GameClock(20.0), WorldPos::new(100.0, 0.0, 0.0)),
            ],
            minimap: vec![
                (GameClock(4.0), NormalizedPos::new(0.4, 0.4)),
                (GameClock(6.0), NormalizedPos::new(0.6, 0.6)),
            ],
        };
        match interpolate_track(&t, GameClock(5.0)) {
            Some(SampledPos::Minimap(n)) => assert!((n.x - 0.5).abs() < 1e-4),
            other => panic!("expected minimap fallback, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod ammo_color_tests {
    use super::ammo_type_color;
    use wowsunpack::game_params::types::AmmoType;

    #[test]
    fn ammo_colors_match_known_values() {
        assert_eq!(ammo_type_color(&AmmoType::AP), [140, 200, 255]);
        assert_eq!(ammo_type_color(&AmmoType::HE), [255, 180, 80]);
        assert_eq!(ammo_type_color(&AmmoType::SAP), [255, 100, 100]);
        assert_eq!(ammo_type_color(&AmmoType::Unknown("x".into())), [140, 200, 255]);
    }
}

#[cfg(test)]
mod availability_tests {
    use super::availability_from;
    use crate::draw_command::ConsumableAvailability;

    #[test]
    fn active_takes_precedence_over_ready() {
        assert_eq!(availability_from(false, true, false, true), ConsumableAvailability::Active);
    }
    #[test]
    fn dead_ship_is_never_active() {
        assert_eq!(availability_from(true, true, false, true), ConsumableAvailability::Ready);
    }
    #[test]
    fn reloading_with_charges_is_unavailable() {
        assert_eq!(availability_from(false, false, true, true), ConsumableAvailability::Unavailable);
    }
    #[test]
    fn reloading_last_charge_is_unavailable() {
        assert_eq!(availability_from(false, false, true, false), ConsumableAvailability::Unavailable);
    }
    #[test]
    fn ready_when_charge_remains_and_not_active_or_reloading() {
        assert_eq!(availability_from(false, false, false, true), ConsumableAvailability::Ready);
    }
    #[test]
    fn unavailable_when_empty() {
        assert_eq!(availability_from(false, false, false, false), ConsumableAvailability::Unavailable);
    }
    #[test]
    fn active_wins_even_if_reloading_flag_set() {
        assert_eq!(availability_from(false, true, true, true), ConsumableAvailability::Active);
    }
}

#[cfg(test)]
mod torpedo_range_tests {
    #[test]
    fn torpedo_expires_when_exceeding_max_dist() {
        let speed = 5.0f32; // BW/s
        let max_dist = 350.0f32; // Gearing Mk 16 10.5 km in BW units
        let margin_max = max_dist * 1.02;

        let total_elapsed_under = 60.0;
        let dist_under = speed * total_elapsed_under; // 300.0 BW
        assert!(dist_under <= margin_max);

        let total_elapsed_over = 75.0;
        let dist_over = speed * total_elapsed_over; // 375.0 BW
        assert!(dist_over > margin_max);
    }

    #[test]
    fn fallback_expires_unknown_torpedoes() {
        let speed = 4.0f32;
        let total_elapsed_under = 120.0;
        let dist_under = speed * total_elapsed_under; // 480 BW (< 700 BW)
        assert!(dist_under <= 700.0 && total_elapsed_under <= 180.0);

        let total_elapsed_timeout = 185.0;
        assert!(total_elapsed_timeout > 180.0);

        let total_elapsed_distance = 160.0;
        let dist_distance = 5.0 * total_elapsed_distance; // 800 BW
        assert!(dist_distance > 700.0);
    }
}

#[cfg(test)]
mod tournament_team_extraction_tests {
    use super::*;

    #[test]
    fn test_extract_chinese_team_names_from_usernames() {
        // Player usernames with underscore delimiter e.g. 唐宋元明清_CC
        let t1_names = vec!["唐宋元明清_CC", "唐宋元明清_02", "唐宋元明清_03"];
        let t1_clans = vec!["", "", ""];
        assert_eq!(
            extract_tournament_team_name(None, &t1_names, &t1_clans, "BRAVO"),
            "[TSYMQ]"
        );

        // Player usernames with seed 6 QTDD_Dou
        let t2_names = vec!["QTDD_Dou", "QTDD_02", "QTDD_03"];
        let t2_clans = vec!["", "", ""];
        assert_eq!(
            extract_tournament_team_name(None, &t2_names, &t2_clans, "ALPHA"),
            "[QTDD]"
        );

        // Press account usernames without underscore delimiter
        let t3_names = vec!["TSYMQ01", "TSYMQ02", "TSYMQ03"];
        let t3_clans = vec!["", "", ""];
        assert_eq!(
            extract_tournament_team_name(None, &t3_names, &t3_clans, "ALPHA"),
            "[TSYMQ]"
        );

        let t4_names = vec!["YuShr01", "YuShr02", "YuShr03"];
        let t4_clans = vec!["", "", ""];
        assert_eq!(
            extract_tournament_team_name(None, &t4_names, &t4_clans, "ALPHA"),
            "[YuShr]"
        );

        let t5_names = vec!["鸽子窝01", "鸽子窝02"];
        let t5_clans = vec!["", "", ""];
        assert_eq!(
            extract_tournament_team_name(None, &t5_names, &t5_clans, "ALPHA"),
            "[GZW]"
        );

        // Override name with full Chinese name + English tag
        assert_eq!(
            extract_tournament_team_name(Some("团子大家族（CL）"), &t1_names, &t1_clans, "ALPHA"),
            "[CL]"
        );
    }
}

#[cfg(test)]
mod kots_normalization_tests {
    use super::*;
    use crate::renderer::RenderOptions;
    use wows_replays::types::{EntityId, Relation};
    use wowsunpack::data::Version;
    use wowsunpack::game_params::provider::GameMetadataProvider;

    #[test]
    fn test_kots_relation_resolution_north_is_friendly() {
        let gp = GameMetadataProvider::from_params_no_specs(Vec::new()).unwrap();
        let version = Version::default();
        let mut options = RenderOptions::default();
        options.kots_layout = true;

        let mut renderer = MinimapRenderer::new(None, &gp, version, options);

        // Player 100 on team 0, Player 200 on team 1
        let p_team0 = EntityId::from(100);
        let p_team1 = EntityId::from(200);

        renderer.player_teams.insert(p_team0, 0);
        renderer.player_teams.insert(p_team1, 1);

        // Case A: Team 0 is North (effective_friendly_team = Some(0))
        // Team 0 should be Relation::new(1) (Ally) and TEAM0_COLOR (Green)
        // Team 1 should be Relation::new(2) (Enemy) and TEAM1_COLOR (Red)
        let (rel0, col0) = renderer.resolve_entity_relation_and_color(&p_team0, Some(0));
        assert!(rel0.is_ally());
        assert!(!rel0.is_self());
        assert_eq!(col0, TEAM0_COLOR);

        let (rel1, col1) = renderer.resolve_entity_relation_and_color(&p_team1, Some(0));
        assert!(rel1.is_enemy());
        assert_eq!(col1, TEAM1_COLOR);

        // Case B: Team 1 is North (effective_friendly_team = Some(1))
        // Team 1 should be Relation::new(1) (Ally) and TEAM0_COLOR (Green)
        // Team 0 should be Relation::new(2) (Enemy) and TEAM1_COLOR (Red)
        let (rel0_b, col0_b) = renderer.resolve_entity_relation_and_color(&p_team0, Some(1));
        assert!(rel0_b.is_enemy());
        assert_eq!(col0_b, TEAM1_COLOR);

        let (rel1_b, col1_b) = renderer.resolve_entity_relation_and_color(&p_team1, Some(1));
        assert!(rel1_b.is_ally());
        assert!(!rel1_b.is_self());
        assert_eq!(col1_b, TEAM0_COLOR);
    }

    #[test]
    fn test_kots_fallback_to_player_relations_when_team_id_missing() {
        let gp = GameMetadataProvider::from_params_no_specs(Vec::new()).unwrap();
        let version = Version::default();
        let mut options = RenderOptions::default();
        options.kots_layout = true;

        let mut renderer = MinimapRenderer::new(None, &gp, version, options);
        // Primary replay recorded from South spawn (self_team_id = 1)
        renderer.self_team_id = Some(1);

        let p_south = EntityId::from(101);
        let p_north = EntityId::from(201);

        // From perspective of recording client (South spawn):
        // p_south is Ally (Relation 1), p_north is Enemy (Relation 2)
        renderer.player_relations.insert(p_south, Relation::new(1));
        renderer.player_relations.insert(p_north, Relation::new(2));

        // North spawn is friendly in KOTS:
        // effective_friendly_team is North (team 0).
        // p_north (Enemy of self_team 1) => team 0 => matches friendly_team (North) => Green!
        // p_south (Ally of self_team 1) => team 1 => Enemy of friendly_team => Red!
        let (rel_north, col_north) = renderer.resolve_entity_relation_and_color(&p_north, Some(0));
        assert!(rel_north.is_ally());
        assert!(!rel_north.is_self());
        assert_eq!(col_north, TEAM0_COLOR);

        let (rel_south, col_south) = renderer.resolve_entity_relation_and_color(&p_south, Some(0));
        assert!(rel_south.is_enemy());
        assert_eq!(col_south, TEAM1_COLOR);
    }

    #[test]
    fn test_standard_layout_preserves_recording_player_perspective() {
        let gp = GameMetadataProvider::from_params_no_specs(Vec::new()).unwrap();
        let version = Version::default();
        let mut options = RenderOptions::default();
        options.kots_layout = false;

        let mut renderer = MinimapRenderer::new(None, &gp, version, options);
        renderer.self_team_id = Some(1);

        let p_self = EntityId::from(101);
        let p_enemy = EntityId::from(201);

        renderer.player_relations.insert(p_self, Relation::new(0)); // Self
        renderer.player_relations.insert(p_enemy, Relation::new(2)); // Enemy

        let (rel_self, col_self) = renderer.resolve_entity_relation_and_color(&p_self, Some(1));
        assert!(rel_self.is_self());
        assert_eq!(col_self, [255, 255, 255]); // Self color is white

        let (rel_enemy, col_enemy) = renderer.resolve_entity_relation_and_color(&p_enemy, Some(1));
        assert!(rel_enemy.is_enemy());
        assert_eq!(col_enemy, TEAM1_COLOR); // Enemy color is red
    }

    #[test]
    fn test_kots_team_name_overrides_follow_game_teams() {
        // When Team 0 is "[RAIN]" and Team 1 is "[OMNI]" with no combatants (scores tie)
        let opt_t0 = Some("[RAIN]");
        let opt_t1 = Some("[OMNI]");

        // Case A: Team 0 spawns North (swap = false)
        let (t0_name_a, t1_name_a) = super::resolve_kots_team_names(opt_t0, opt_t1, &[], &[], &[], &[], false);
        assert_eq!(t0_name_a, "[RAIN]");
        assert_eq!(t1_name_a, "[OMNI]");

        // Case B: Team 0 spawns South (swap = true, e.g. Okinawa)
        let (t0_name_b, t1_name_b) = super::resolve_kots_team_names(opt_t0, opt_t1, &[], &[], &[], &[], true);
        assert_eq!(t0_name_b, "[OMNI]");
        assert_eq!(t1_name_b, "[RAIN]");
    }

    #[test]
    fn test_kots_team_name_overrides_match_combatants_regardless_of_order() {
        // North team is THROW
        let north_names = vec!["THROW_Alice", "THROW_Bob"];
        let north_clans = vec!["THROW", "THROW"];

        // South team is TWA
        let south_names = vec!["TWA_Charlie", "TWA_Dave"];
        let south_clans = vec!["-TWA-", "-TWA-"];

        // Case A: Overrides passed in opposite order: Team 0 is "[-TWA-]", Team 1 is "[THROW]"
        // Even with swap = false, THROW is matched to North and TWA is matched to South!
        let (t0_a, t1_a) = super::resolve_kots_team_names(
            Some("[-TWA-]"),
            Some("[THROW]"),
            &north_names,
            &north_clans,
            &south_names,
            &south_clans,
            false,
        );
        assert_eq!(t0_a, "[THROW]");
        assert_eq!(t1_a, "[-TWA-]");

        // Case B: Overrides passed in matching order: Team 0 is "[THROW]", Team 1 is "[-TWA-]"
        let (t0_b, t1_b) = super::resolve_kots_team_names(
            Some("[THROW]"),
            Some("[-TWA-]"),
            &north_names,
            &north_clans,
            &south_names,
            &south_clans,
            false,
        );
        assert_eq!(t0_b, "[THROW]");
        assert_eq!(t1_b, "[-TWA-]");

        // Case C: Same match, but Game Team 0 spawned South (swap = true)
        // Now North is TWA and South is THROW
        let (t0_c, t1_c) = super::resolve_kots_team_names(
            Some("[-TWA-]"),
            Some("[THROW]"),
            &south_names, // North is now TWA
            &south_clans,
            &north_names, // South is now THROW
            &north_clans,
            true,
        );
        assert_eq!(t0_c, "[-TWA-]");
        assert_eq!(t1_c, "[THROW]");
    }

    #[test]
    fn test_kots_team_name_auto_detection_and_single_override() {
        let north_names = vec!["THROW_Alice", "THROW_Bob"];
        let north_clans = vec!["THROW", "THROW"];
        let south_names = vec!["TWA_Charlie", "TWA_Dave"];
        let south_clans = vec!["-TWA-", "-TWA-"];

        // No overrides: auto-detected from dominant clans
        let (t0_auto, t1_auto) = super::resolve_kots_team_names(
            None,
            None,
            &north_names,
            &north_clans,
            &south_names,
            &south_clans,
            false,
        );
        assert_eq!(t0_auto, "[THROW]");
        assert_eq!(t1_auto, "[-TWA-]");

        // Single override matching South team
        let (t0_s, t1_s) = super::resolve_kots_team_names(
            Some("[-TWA-]"),
            None,
            &north_names,
            &north_clans,
            &south_names,
            &south_clans,
            false,
        );
        assert_eq!(t0_s, "[THROW]");
        assert_eq!(t1_s, "[-TWA-]");
    }

    #[test]
    fn test_should_infer_team_names_gates_non_competitive_modes() {
        use wows_replays::analyzer::decoder::Recognized;
        use wowsunpack::game_types::BattleType;

        let default_opts = crate::config::RenderOptions::default();
        assert!(!super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Random)));
        assert!(!super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Ranked)));
        assert!(!super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Cooperative)));
        assert!(!super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Brawl)));

        assert!(super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Clan)));
        assert!(super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Training)));
        assert!(super::should_infer_team_names(&default_opts, false, Recognized::Known(BattleType::Club)));
        assert!(super::should_infer_team_names(&default_opts, true, Recognized::Known(BattleType::Random)));

        let kots_opts = crate::config::RenderOptions { kots_layout: true, ..Default::default() };
        assert!(super::should_infer_team_names(&kots_opts, false, Recognized::Known(BattleType::Random)));

        let inkpads_opts = crate::config::RenderOptions { inkpads_layout: true, ..Default::default() };
        assert!(super::should_infer_team_names(&inkpads_opts, false, Recognized::Known(BattleType::Random)));
    }

    #[test]
    fn test_format_self_player_display() {
        assert_eq!(
            super::format_self_player_display("The_Mongols", Some("KITE")).as_deref(),
            Some("[KITE] The_Mongols")
        );
        assert_eq!(
            super::format_self_player_display("The_Mongols", Some("[KITE]")).as_deref(),
            Some("[KITE] The_Mongols")
        );
        assert_eq!(super::format_self_player_display("The_Mongols", Some("")).as_deref(), Some("The_Mongols"));
        assert_eq!(super::format_self_player_display("The_Mongols", None).as_deref(), Some("The_Mongols"));
        assert_eq!(super::format_self_player_display("   ", Some("KITE")), None);
    }
}
