use clap::Parser;
use indicatif::ProgressBar;
use indicatif::ProgressStyle;
use rootcause::prelude::*;
use std::cell::Cell;
use std::fs::File;
use std::path::PathBuf;
use tracing::info;
use tracing::warn;
use wowsunpack::data::ResourceLoader;
use wowsunpack::data::TranslationKey;
use wowsunpack::data::Version;
use wowsunpack::game_data;
use wowsunpack::game_params::provider::GameMetadataProvider;
use wowsunpack::game_params::types::GameParamProvider;
use wowsunpack::game_params::types::Param;
use wowsunpack::vfs::VfsPath;

use wows_battle_world::merged::MergedReplays;
use wows_replays::ReplayFile;
use wows_replays::game_constants::GameConstants;

use wows_minimap_renderer::EncoderKind;
use wows_minimap_renderer::VideoCodec;
use wows_minimap_renderer::assets::load_building_icons;
use wows_minimap_renderer::assets::load_consumable_icons;
use wows_minimap_renderer::assets::load_death_cause_icons;
use wows_minimap_renderer::assets::load_flag_icons;
use wows_minimap_renderer::assets::load_map_image;
use wows_minimap_renderer::assets::load_map_info;
use wows_minimap_renderer::assets::load_packed_image;
use wows_minimap_renderer::assets::load_plane_icons;
use wows_minimap_renderer::assets::load_powerup_icons;
use wows_minimap_renderer::assets::load_ribbon_icons;
use wows_minimap_renderer::assets::load_ship_icons;
use wows_minimap_renderer::config::RendererConfig;
use wows_minimap_renderer::drawing::ImageTarget;
use wows_minimap_renderer::encoder::Mode as EncoderMode;
use wows_minimap_renderer::renderer::MinimapRenderer;
use wows_minimap_renderer::video::CodecChoice;
use wows_minimap_renderer::video::DumpMode;
use wows_minimap_renderer::video::RenderStage;
use wows_minimap_renderer::video::VideoEncoder;

#[derive(Clone, Copy, clap::ValueEnum)]
enum CodecArg {
    H264,
    H265,
    Av1,
}

impl From<CodecArg> for VideoCodec {
    fn from(c: CodecArg) -> Self {
        match c {
            CodecArg::H264 => VideoCodec::H264,
            CodecArg::H265 => VideoCodec::H265,
            CodecArg::Av1 => VideoCodec::Av1,
        }
    }
}

/// Generates a minimap timelapse video from a WoWS replay
#[derive(Parser)]
#[command(name = "Minimap Renderer")]
struct Args {
    /// Path to the World of Warships game directory
    #[arg(short = 'g', long = "game", required_unless_present_any = ["generate_config", "check_encoder", "verify_extracted", "extracted_dir"])]
    game_dir: Option<PathBuf>,

    /// Path to pre-extracted renderer data directory (alternative to --game)
    #[arg(long, required_unless_present_any = ["generate_config", "check_encoder", "verify_extracted", "game_dir"])]
    extracted_dir: Option<PathBuf>,

    /// Output MP4 file path, for dumping may not be specified to dump to stdout instead
    #[arg(short, long, required_unless_present_any = ["generate_config", "check_encoder", "verify_extracted", "dump_frame", "dump_frames"])]
    output: Option<PathBuf>,

    /// Dump a single frame as PNG instead of rendering video (specify frame number, 'mid' for midpoint or 'last' for last frame)
    #[arg(long, conflicts_with = "dump_frames")]
    dump_frame: Option<String>,

    /// Dump all frames as PNGs instead of rendering video
    #[arg(long, conflicts_with = "dump_frame")]
    dump_frames: bool,

    /// Show player names above ship icons (off by default; matches the desktop default)
    #[arg(long, conflicts_with = "no_player_names")]
    show_player_names: bool,

    /// Hide player names above ship icons
    #[arg(long)]
    no_player_names: bool,

    /// Hide ship names above ship icons
    #[arg(long)]
    no_ship_names: bool,

    /// Hide capture point zones
    #[arg(long)]
    no_capture_points: bool,

    /// Hide building markers
    #[arg(long)]
    no_buildings: bool,

    /// Hide camera/look direction indicators
    #[arg(long, alias = "no-turret-direction")]
    no_camera_direction: bool,

    /// Hide selected armament/ammo type below ship icons
    #[arg(long)]
    no_armament: bool,

    /// Hide the kill feed
    #[arg(long)]
    no_kill_feed: bool,

    /// Hide chat messages
    #[arg(long)]
    no_chat: bool,

    /// Show position trail heatmap (rainbow coloring)
    #[arg(long)]
    show_trails: bool,

    /// Hide trails for dead ships
    #[arg(long)]
    no_dead_trails: bool,

    /// Show speed-based trails (blue=slow, red=fast)
    #[arg(long)]
    show_speed_trails: bool,

    /// Show ship config range circles (detection, battery, etc.)
    #[arg(long)]
    show_ship_config: bool,

    /// Force the self-perspective stats panel on (mutually exclusive with team rosters).
    #[arg(long, conflicts_with = "no_stats_panel")]
    stats_panel: bool,

    /// Force the self-perspective stats panel off.
    #[arg(long)]
    no_stats_panel: bool,

    /// Include the pre-battle phase (spawn and countdown) at the start of the
    /// video. By default rendering begins at battle start.
    #[arg(long)]
    include_pre_battle: bool,

    /// Path to TOML config file
    #[arg(long)]
    config: Option<PathBuf>,

    /// Print default TOML config to stdout and exit
    #[arg(long)]
    generate_config: bool,

    /// Check encoder availability (GPU/CPU) and exit
    #[arg(long)]
    check_encoder: bool,

    /// Force CPU encoder (no GPU). Combine with --codec to pick the CPU encoder.
    #[arg(long)]
    cpu: bool,

    /// Video codec for output. Defaults to the best codec supported by the
    /// active backend (GPU H.265 if available, otherwise CPU AV1).
    #[arg(long, value_enum)]
    codec: Option<CodecArg>,

    /// Target average bitrate in kilobits per second. Applies to H.264/H.265
    /// (VBR target); for AV1 the encoder picks a quantizer to meet the rate.
    /// Mutually exclusive with --max-size-mib.
    #[arg(long, conflicts_with = "max_size_mib")]
    bitrate_kbps: Option<u32>,

    /// Target a maximum encoded file size in MiB. The bitrate is derived from
    /// the match duration with a small safety margin. Mutually exclusive with
    /// --bitrate-kbps.
    #[arg(long, conflicts_with = "bitrate_kbps")]
    max_size_mib: Option<u32>,

    /// Path to a custom bold font file to override the primary font (CJK fallbacks are still loaded from VFS)
    #[arg(long)]
    font: Option<PathBuf>,

    /// Disable progress bar and use log output instead
    #[arg(long)]
    no_progress: bool,

    /// Path to a constants JSON file (from wows-constants repo) to override
    /// consumable IDs, battle stages, etc.
    #[arg(short = 'c', long = "constants")]
    constants: Option<PathBuf>,

    /// Recreate game_params.rkyv from VFS GameParams.data if deserialization fails
    /// (useful when the internal format changes between versions)
    #[arg(long)]
    recreate_game_params: bool,

    /// Verify pre-extracted game data under --extracted-dir and exit
    #[arg(long)]
    verify_extracted: bool,

    /// The replay file to process (primary perspective)
    #[arg(required_unless_present_any = ["generate_config", "check_encoder", "verify_extracted"])]
    replay: Option<PathBuf>,

    /// Rotate stats panel layout and scale coordinates for 16:9 aspect ratio
    #[arg(long = "aspect-ratio-16-9")]
    aspect_ratio_16_9: bool,

    /// Scale up ship icons, text, and other elements for readability
    #[arg(long = "large-elements")]
    large_elements: bool,

    /// Use compact spacing for statistics cards
    #[arg(long = "compact-stats")]
    compact_stats: bool,

    /// Adjust fonts, margins, and layouts specifically for Discord uploads/embeds
    #[arg(long = "discord-layout")]
    discord_layout: bool,

    /// Enable high-density webapp/VOD Vault layout (Profile 1: self stats, friendly + enemy tables, inline feeds)
    #[arg(long = "inkpads-layout")]
    inkpads_layout: bool,

    /// Enable Clan Battles dual-table focus layout (Profile 2: 60/40 friendly-weighted dual tables + top scoreboard strip)
    #[arg(long = "inkpads-dual-layout")]
    inkpads_dual_layout: bool,

    /// Enable King of the Sea (KOTS) tournament dual-render layout (dual team tables, scoreboard strip above map)
    #[arg(long = "kots-layout")]
    kots_layout: bool,

    /// Scale factor for the ship icon package (icon, outline halo, HP bar, ship/player names, consumable icons). Default: 1.35 in kots-layout, 1.0 otherwise.
    #[arg(long = "ship-scale")]
    ship_scale: Option<f32>,

    /// Override team 0 display name in scoreboard and table (e.g. "[BONKZ]")
    #[arg(long = "team0-name", allow_hyphen_values = true)]
    team0_name: Option<String>,

    /// Override team 1 display name in scoreboard and table (e.g. "[KITED]")
    #[arg(long = "team1-name", allow_hyphen_values = true)]
    team1_name: Option<String>,

    /// Override the statistics side panel width in pixels
    #[arg(long)]
    stats_panel_width: Option<u32>,

    /// Backward compatibility alias for --merge (Red/opponent replay)
    #[arg(long = "red-replay")]
    red_replay: Option<PathBuf>,

    /// Additional replay files from other players in the same match. Their
    /// state is merged into the primary perspective to remove fog of war.
    /// Arena IDs must match across all replays.
    #[arg(long = "merge")]
    merge: Vec<PathBuf>,

    /// Path to a JSON file containing tournament roster / player mappings (maps PA account IDs to real player names and team tags)
    #[arg(long = "roster-json")]
    roster_json: Option<PathBuf>,
}

fn main() -> Result<(), Report> {
    let args = Args::parse();

    tracing_subscriber::fmt().with_target(false).with_ansi(false).with_writer(std::io::stderr).init();

    // Handle --generate-config before anything else
    if args.generate_config {
        print!("{}", RendererConfig::generate_default_toml());
        return Ok(());
    }

    // Handle --check-encoder
    if args.check_encoder {
        let status = wows_minimap_renderer::check_encoder();
        print!("{status}");
        return Ok(());
    }

    // Handle --verify-extracted
    if args.verify_extracted {
        let extracted = args
            .extracted_dir
            .as_ref()
            .ok_or_else(|| report!("--extracted-dir is required with --verify-extracted"))?;
        return verify_extracted_dir(extracted, args.recreate_game_params);
    }

    let output = match &args.output {
        None => {
            // Checking here so that video rendering can safely unwrap() later
            if !args.dump_frames && args.dump_frame.is_none() {
                bail!("output is required");
            }
            None
        }
        Some(path) => path.to_str(),
    };
    let replay_path = args.replay.as_ref().ok_or_else(|| report!("replay is required"))?;

    let dump_mode = match args.dump_frame.as_deref() {
        Some("mid") => Some(DumpMode::Midpoint),
        Some("last") => Some(DumpMode::Last),
        Some(n) => Some(DumpMode::Frame(n.parse::<usize>().context("invalid --dump-frame number")?)),
        None => None,
    };

    info!("Parsing replay");
    let replay_file = ReplayFile::from_file(replay_path)?;
    let replay_version = Version::try_from_client_exe(&replay_file.meta.clientVersionFromExe).ok_or_else(|| {
        report!("invalid clientVersionFromExe in replay metadata: {}", replay_file.meta.clientVersionFromExe)
    })?;

    // Optional merge replays from other players in the same match. Loaded eagerly
    // so a bad file fails before we touch game data. Arena IDs are validated in
    // the packet loop below, after enough packets have been processed to populate
    // each controller's arena_id from the OnArenaStateReceived RPC.
    let mut merge_files = args.merge.clone();
    if let Some(ref p) = args.red_replay {
        merge_files.push(p.clone());
    }
    let merge_replays: Vec<ReplayFile> = merge_files
        .iter()
        .map(|p| ReplayFile::from_file(p).attach_with(|| format!("loading merge replay: {}", p.display())))
        .collect::<Result<_, _>>()?;
    for r in &merge_replays {
        if r.meta.clientVersionFromExe != replay_file.meta.clientVersionFromExe {
            bail!(
                "Merge replay version mismatch (primary={}, merge={}, player={})",
                replay_file.meta.clientVersionFromExe,
                r.meta.clientVersionFromExe,
                r.meta.playerName
            );
        }
        info!(player = %r.meta.playerName, "Loaded merge replay");
    }

    // Load game data from either a pre-extracted directory or full game install
    let mut resolved_extracted: Option<PathBuf> = None;
    if let Some(ref extracted) = args.extracted_dir {
        match resolve_extracted_dir(extracted, &replay_version) {
            Ok(p) => resolved_extracted = Some(p),
            Err(e) => {
                if args.game_dir.is_some() {
                    warn!("Extracted dir check failed ({e}); falling back to --game directory");
                } else {
                    return Err(e);
                }
            }
        }
    }

    let (vfs_owned, specs, game_params, controller_game_params) = if let Some(ref resolved) = resolved_extracted {
        match load_from_extracted(resolved, &replay_version, args.recreate_game_params) {
            Ok(data) => data,
            Err(e) if args.game_dir.is_some() => {
                warn!("Failed loading from extracted data ({e}); falling back to --game directory");
                let game_dir = args.game_dir.as_ref().unwrap();
                load_from_game_dir(game_dir, &replay_version)?
            }
            Err(e) => return Err(e),
        }
    } else {
        let game_dir = args
            .game_dir
            .as_ref()
            .ok_or_else(|| report!("game directory or extracted directory is required"))?;
        load_from_game_dir(game_dir, &replay_version)?
    };
    let vfs = &vfs_owned;

    info!("Loading fonts and icons");
    let game_fonts = wows_minimap_renderer::assets::load_game_fonts_with_fallbacks_and_override(
        vfs,
        &[],
        args.font.as_deref(),
    );
    let version = Some(&replay_version);
    let ship_icons = load_ship_icons(vfs, version);
    let plane_icons = load_plane_icons(vfs, version);
    let building_icons = load_building_icons(vfs, version);
    let consumable_icons = load_consumable_icons(vfs, version);
    let ribbon_icons = load_ribbon_icons(vfs, wowsunpack::game_assets::GuiAssetDir::Ribbons, version);
    let subribbon_icons = load_ribbon_icons(vfs, wowsunpack::game_assets::GuiAssetDir::SubRibbons, version);
    let death_cause_icons = load_death_cause_icons(vfs, wows_minimap_renderer::assets::ICON_SIZE, version);
    let powerup_icons = load_powerup_icons(vfs, wows_minimap_renderer::assets::ICON_SIZE, version);
    let flag_icons = load_flag_icons(vfs, version);

    // The wows-constants JSON for the build: --constants, else the dump's own constants.json.
    let overrides: Option<serde_json::Value> = if let Some(ref constants_path) = args.constants {
        let data = std::fs::read_to_string(constants_path)
            .context_with(|| format!("Failed to read constants file {}", constants_path.display()))?;
        let json: serde_json::Value = serde_json::from_str(&data).context("Failed to parse constants JSON")?;
        info!("Loaded replay constants from {}", constants_path.display());
        Some(json)
    } else if let Some(ref resolved) = resolved_extracted {
        let auto_constants = resolved.join("constants.json");
        if auto_constants.exists() {
            match std::fs::read_to_string(&auto_constants) {
                Ok(data) => match serde_json::from_str::<serde_json::Value>(&data) {
                    Ok(json) => {
                        info!("Loaded constants from dump: {}", auto_constants.display());
                        Some(json)
                    }
                    Err(e) => {
                        warn!(path = %auto_constants.display(), error = %e, "Failed to parse constants.json; ignoring");
                        None
                    }
                },
                Err(e) => {
                    warn!(path = %auto_constants.display(), error = %e, "Failed to read constants.json; ignoring");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let game_constants = GameConstants::for_build(Some(vfs), overrides.as_ref(), Some(replay_version));

    if let Some(mode_name) = game_constants.game_mode_name(replay_file.meta.gameMode as i32) {
        info!(mode = %mode_name, id = replay_file.meta.gameMode, "Game mode");
    }

    // Load map image and metadata from game files
    let map_name = &replay_file.meta.mapName;
    let map_image = load_map_image(map_name, vfs);
    let map_info = load_map_info(map_name, vfs);

    let game_duration = replay_file.meta.duration as f32;

    // Load config: --config path > exe-adjacent minimap_renderer.toml > defaults
    let mut config = if let Some(config_path) = &args.config {
        RendererConfig::load(config_path)?
    } else {
        // Try exe-adjacent config file
        let exe_config = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("minimap_renderer.toml")));
        match exe_config {
            Some(path) if path.exists() => {
                info!(path = ?path, "Loading config");
                RendererConfig::load(&path)?
            }
            _ => RendererConfig::default(),
        }
    };
    // Merged/dual replays default to a clean 1:1 map layout without stats panel sidebars
    let merge_mode = !args.merge.is_empty() || args.red_replay.is_some();
    if merge_mode && !args.stats_panel && !args.kots_layout && !args.inkpads_dual_layout {
        config.show_stats_panel = false;
    }
    config.apply_cli_overrides(&wows_minimap_renderer::config::CliOverrides {
        show_player_names: args.show_player_names,
        no_player_names: args.no_player_names,
        no_ship_names: args.no_ship_names,
        no_capture_points: args.no_capture_points,
        no_buildings: args.no_buildings,
        no_camera_direction: args.no_camera_direction,
        no_armament: args.no_armament,
        no_kill_feed: args.no_kill_feed,
        no_chat: args.no_chat,
        show_trails: args.show_trails,
        no_dead_trails: args.no_dead_trails,
        show_speed_trails: args.show_speed_trails,
        show_ship_config: args.show_ship_config,
        stats_panel: args.stats_panel,
        no_stats_panel: args.no_stats_panel,
        include_pre_battle: args.include_pre_battle,
        large_elements: args.large_elements,
        compact_stats: args.compact_stats,
        aspect_ratio_16_9: args.aspect_ratio_16_9,
        discord_layout: args.discord_layout,
        inkpads_layout: args.inkpads_layout,
        inkpads_dual_layout: args.inkpads_dual_layout,
        kots_layout: args.kots_layout,
        ship_scale: args.ship_scale,
        team0_name: args.team0_name.clone(),
        team1_name: args.team1_name.clone(),
        stats_panel_width: args.stats_panel_width,
    });
    let include_pre_battle = config.include_pre_battle;
    let mut options = config.into_render_options();
    options.ship_config_visibility = wows_minimap_renderer::ShipConfigVisibility::SelfOnly;

    let mut target = ImageTarget::with_side_panel(
        map_image,
        game_fonts.clone(),
        ship_icons,
        plane_icons,
        building_icons,
        consumable_icons,
        ribbon_icons,
        subribbon_icons,
        death_cause_icons,
        powerup_icons,
        wows_minimap_renderer::drawing::SidePanelLayout::from_options(&options),
        options.large_elements,
        options.aspect_ratio_16_9,
        options.discord_layout,
        options.stats_panel_width,
    );
    target.inkpads_layout = options.inkpads_layout;
    target.inkpads_dual_layout = options.inkpads_dual_layout;
    target.kots_layout = options.kots_layout;
    target.ship_scale = options.ship_scale;

    // Load self player's ship param & silhouette for the stats panel and metadata output
    let self_ship_param = replay_file
        .meta
        .vehicles
        .iter()
        .find(|v| v.relation == 0)
        .and_then(|v| GameParamProvider::game_param_by_id(&game_params, v.shipId));
    let self_ship_name = self_ship_param.as_ref().and_then(|p| game_params.localized_name_from_param(p));
    let self_silhouette = self_ship_param.and_then(|param| {
        let path = format!("gui/ships_silhouettes/{}.png", param.index());
        let img = load_packed_image(&path, vfs)?;
        Some(img.into_rgba8())
    });

    // Load default player emblem/dogtag for the stats panel
    let default_emblem = load_packed_image("gui/dogTags/DT_Default.png", vfs)
        .or_else(|| load_packed_image("gui/dog_tags/DT_Default.png", vfs))
        .or_else(|| load_packed_image("gui/dogtags/DT_Default.png", vfs))
        .or_else(|| load_packed_image("gui/dog_tags/dt_default.png", vfs))
        .or_else(|| load_packed_image("gui/dogtags/dt_default.png", vfs))
        .or_else(|| load_packed_image("gui/dogTags/default.png", vfs))
        .or_else(|| load_packed_image("gui/dog_tags/default.png", vfs))
        .or_else(|| load_packed_image("gui/dogtags/default.png", vfs))
        .or_else(|| image::load_from_memory(include_bytes!("DT_Default.png")).ok())
        .map(|img| img.into_rgba8());

    if default_emblem.is_none() {
        warn!("Failed to load default player emblem/dogtag from packed assets");
    }

    // Pre-scan vehicle facts + damage events so roster HP, consumable
    // inventories, and damage columns render from frame zero (the desktop
    // renderer does the same in playback.rs). Without this, team-roster mode
    // ships up with empty inventories and damage stuck at 0 until the live
    // controller catches up.
    let primary_with_alts: Vec<&ReplayFile> = std::iter::once(&replay_file).chain(merge_replays.iter()).collect();
    let clock_offsets = wows_battle_world::merged::scan_clock_offsets(
        &specs,
        &game_constants,
        replay_version,
        &primary_with_alts,
    );
    let vehicle_facts = wows_replays::analyzer::battle_controller::merged::gather_replay_facts(
        &game_constants,
        replay_version,
        &specs,
        &primary_with_alts,
    );
    let damage_events = wows_battle_world::merged::gather_damage_events_with_offsets(
        &controller_game_params,
        &game_constants,
        replay_version,
        &specs,
        &primary_with_alts,
        Some(&clock_offsets),
    );
    let combat_hits = wows_battle_world::merged::gather_combat_hits(
        &controller_game_params,
        &game_constants,
        replay_version,
        &specs,
        &primary_with_alts,
        Some(&clock_offsets),
    );
    let combat_instructions = wows_battle_world::merged::gather_combat_instructions(
        &controller_game_params,
        &game_constants,
        replay_version,
        &specs,
        &primary_with_alts,
        Some(&clock_offsets),
    );

    let roster_map = match args.roster_json.as_deref() {
        Some(path) => {
            let (roster_team0, roster_team1) = wows_minimap_renderer::roster::load_roster_team_names(path);
            if options.team0_name.is_none() && roster_team0.is_some() {
                options.team0_name = roster_team0;
            }
            if options.team1_name.is_none() && roster_team1.is_some() {
                options.team1_name = roster_team1;
            }
            match wows_minimap_renderer::roster::load_roster_map(path) {
                Ok(map) => Some(map),
                Err(e) => {
                    warn!(error = ?e, path = %path.display(), "Failed to load tournament roster JSON; proceeding without roster overrides");
                    None
                }
            }
        }
        None => None,
    };

    let mut renderer = MinimapRenderer::new(map_info.clone(), &game_params, replay_version, options);
    if let Some(roster) = roster_map {
        renderer.set_roster_overrides(roster);
    }
    renderer.set_fonts(game_fonts);
    renderer.set_flag_icons(flag_icons);
    renderer.set_merged_perspectives(!merge_replays.is_empty());
    renderer.set_vehicle_facts(vehicle_facts.clone());
    renderer.set_damage_events(damage_events);
    renderer.set_combat_hits(combat_hits);
    renderer.set_combat_instructions(combat_instructions);
    let salvo_flight_times = wows_battle_world::scan::scan_salvo_flight_times(
        &replay_file.meta,
        &controller_game_params,
        &game_constants,
        replay_version,
        &replay_file,
    );
    renderer.set_salvo_flight_times(std::sync::Arc::new(salvo_flight_times));
    if let Some(sil) = self_silhouette {
        renderer.set_self_silhouette(sil);
    }
    if let Some(emb) = default_emblem {
        renderer.set_self_emblem(emb);
    }

    let (cw, ch) = target.canvas_size();
    let mut encoder = VideoEncoder::new(output, dump_mode, args.dump_frames, game_duration, cw, ch);
    let mode = if args.cpu { EncoderMode::ForceCpu } else { EncoderMode::Auto };
    encoder.set_mode(mode);
    let codec_choice = match args.codec {
        None => CodecChoice::Auto,
        Some(c) => {
            let codec: VideoCodec = c.into();
            let kind = if args.cpu { EncoderKind::Cpu } else { EncoderKind::Gpu };
            let status = wows_minimap_renderer::check_encoder();
            if args.cpu && !status.supports(EncoderKind::Cpu, codec) {
                bail!(
                    "codec {codec} is not supported by the CPU backend on this build; available CPU codecs: {}",
                    available_codecs_for(EncoderKind::Cpu, &status)
                );
            }
            if !args.cpu && !status.supports(kind, codec) {
                bail!(
                    "codec {codec} is not supported by the GPU backend on this system; pass --cpu to use software encoding, or pick a supported codec: {}",
                    available_codecs_for(kind, &status)
                );
            }
            CodecChoice::Explicit(codec)
        }
    };
    encoder.set_codec(codec_choice);
    if let Some(kbps) = args.bitrate_kbps {
        let bps = kbps.saturating_mul(1000);
        encoder.set_encoder_config(wows_minimap_renderer::EncoderConfig {
            target_bitrate_bps: Some(bps),
            max_bitrate_bps: Some(bps.saturating_mul(2)),
            av1_quantizer: None,
        });
    } else if let Some(mib) = args.max_size_mib {
        encoder.target_max_file_size((mib as u64) * 1024 * 1024);
    }
    if args.dump_frame.is_none() {
        encoder.init()?;
    }

    let use_progress_bar = !args.no_progress;
    let progress_bar = if use_progress_bar {
        let pb = ProgressBar::new(0);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{msg} [{bar:40}] {pos}/{len} ({eta})")
                .expect("valid progress template")
                .progress_chars("=> "),
        );
        pb.set_message("Encoding");
        let pb_clone = pb.clone();
        let current_stage = Cell::new(RenderStage::Encoding);
        encoder.set_progress_callback(move |p| {
            if p.stage != current_stage.get() {
                current_stage.set(p.stage);
                pb_clone.set_position(0);
                pb_clone.set_message(match p.stage {
                    RenderStage::Encoding => "Encoding",
                    RenderStage::Muxing => "Muxing",
                });
            }
            pb_clone.set_length(p.total);
            pb_clone.set_position(p.current);
        });
        Some(pb)
    } else {
        let last_reported = Cell::new(RenderStage::Encoding);
        encoder.set_progress_callback(move |p| {
            if p.stage != last_reported.get() {
                last_reported.set(p.stage);
                info!(stage = ?p.stage, total = p.total, "Starting stage");
            }
            if p.current % 100 == 0 || p.current == p.total {
                info!(stage = ?p.stage, frame = p.current, total = p.total, "Progress");
            }
        });
        None
    };

    let mut session = MergedReplays::new(
        &specs,
        &controller_game_params,
        &game_constants,
        replay_version,
        &replay_file,
        &merge_replays,
    )
    .map_err(|e| report!("{e}"))?;
    renderer.set_position_timeline(session.position_timeline());
    wows_replay_insights::build::seed_consumable_inventories_from_facts(
        session.world_mut(),
        &vehicle_facts,
        &controller_game_params,
        replay_version,
    );

    if session.replays().len() > 1 {
        for (i, r) in session.replays().iter().enumerate() {
            match session.self_teams()[i] {
                Some(team) => info!(replay = i, player = %r.meta.playerName, team = %team, "Self team"),
                None => {
                    warn!(replay = i, player = %r.meta.playerName, "Failed to detect self team; merge filtering disabled for this perspective")
                }
            }
        }
    }

    // By default the video starts at battle start, skipping the pre-battle
    // spawn and countdown. --include-pre-battle renders from the replay start.
    let render_start = if include_pre_battle {
        wows_replays::types::GameClock(0.0)
    } else {
        session.battle_start_clock().unwrap_or(wows_replays::types::GameClock(0.0))
    };
    if render_start.seconds() > 0.0 {
        info!(start = %render_start, "Skipping pre-battle phase");
    }
    encoder.set_render_start(render_start);

    if session.total_duration().seconds() > 0.0 {
        encoder.set_battle_duration(session.total_duration());
    }

    let mut prev_render_clock = wows_replays::types::GameClock(0.0);
    let mut arena_logged = false;
    let mut dog_tag_resolved = false;
    while let Some(safe_clock) = session.step().map_err(|e| report!("{e}"))? {
        if !arena_logged && let Some(arena) = session.arena_id() {
            info!(arena_id = %arena, replays = session.replays().len(), "Arena IDs match");
            arena_logged = true;
        }
        if safe_clock.0 > prev_render_clock.0 {
            let view = session.world_mut().view();
            renderer.populate_players(&view);
            if !dog_tag_resolved
                && renderer.resolve_self_dog_tag_emblem(vfs)
            {
                dog_tag_resolved = true;
            }
            renderer.update_squadron_info(&view);
            renderer.update_ship_abilities(&view);
            encoder.advance_clock(prev_render_clock, &view, &mut renderer, &mut target);
            prev_render_clock = safe_clock;
        }
    }

    let final_clock = session.total_duration();
    if final_clock.0 > prev_render_clock.0 {
        let view = session.world_mut().view();
        renderer.populate_players(&view);
        if !dog_tag_resolved {
            let _ = renderer.resolve_self_dog_tag_emblem(vfs);
        }
        renderer.update_squadron_info(&view);
        renderer.update_ship_abilities(&view);
        encoder.advance_clock(final_clock, &view, &mut renderer, &mut target);
    }

    session.finish();
    let (t0_name, t1_name) = renderer.resolved_team_names();
    info!("TEAM_ALPHA: {}", t0_name);
    info!("TEAM_BRAVO: {}", t1_name);
    if let Some(self_player) = renderer.self_player_display() {
        info!("SELF_PLAYER: {}", self_player);
    }
    let localized_map = game_params
        .localized_name_from_id(&TranslationKey::new(format!("IDS_{}", replay_file.meta.mapName.to_uppercase())))
        .or_else(|| {
            let disp = replay_file.meta.mapDisplayName.trim();
            if disp.is_empty() {
                None
            } else {
                game_params.localized_name_from_id(&TranslationKey::new(format!("IDS_SPACES/{}", disp.to_uppercase())))
            }
        });
    if let Some(map_display) = localized_map.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        info!("MAP_NAME: {}", map_display);
    }
    if let Some(ship_display) = self_ship_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        info!("SHIP_NAME: {}", ship_display);
    }

    if let Some(wt) = session.world_mut().view().winning_team() {
        let alpha_is_game_team0 = if let Some(north) = renderer.team0_is_north {
            north
        } else {
            renderer.self_team_id() != Some(1)
        };
        let winning_team_is_alpha = if alpha_is_game_team0 { wt == 0 } else { wt == 1 };

        let winner_str = match wt {
            0 | 1 => {
                if winning_team_is_alpha {
                    t0_name.as_str()
                } else {
                    t1_name.as_str()
                }
            }
            _ => "Draw",
        };
        info!("WINNING_TEAM: {}", winner_str);

        let match_result = match (renderer.self_team_id(), wt) {
            (Some(self_t), wt) if wt >= 0 && wt == self_t as i8 => "Victory",
            (Some(_), wt) if wt >= 0 => "Defeat",
            _ => "Draw",
        };
        info!("MATCH_RESULT: {}", match_result);
    }
    {
        let view = session.world_mut().view();
        encoder.finish(&view, &mut renderer, &mut target)?;
    }

    if let Some(pb) = progress_bar {
        pb.finish_and_clear();
    }

    info!("Done");
    Ok(())
}

fn available_codecs_for(kind: EncoderKind, status: &wows_minimap_renderer::encoder::EncoderStatus) -> String {
    let mut names: Vec<&str> =
        VideoCodec::ALL.into_iter().filter(|c| status.supports(kind, *c)).map(VideoCodec::as_str).collect();
    if names.is_empty() {
        names.push("(none)");
    }
    names.join(", ")
}

type LoadedGameData =
    (VfsPath, Vec<wowsunpack::rpc::entitydefs::EntitySpec>, GameMetadataProvider, GameMetadataProvider);

/// Load game data from a full WoWS game installation.
fn load_from_game_dir(game_dir: &std::path::Path, replay_version: &Version) -> Result<LoadedGameData, Report> {
    let replay_build =
        replay_version.build_number().ok_or_else(|| report!("replay version carries no build number"))?;

    // Validate the build early so we can categorize mismatches for the runner
    if let Ok(available_builds) = wowsunpack::game_data::list_available_builds(game_dir)
        && !available_builds.contains(&replay_build)
    {
        let is_newer = available_builds.iter().all(|&b| replay_build > b);
        let is_older = available_builds.iter().all(|&b| replay_build < b);
            if is_newer {
                bail!(
                    "REPLAY_VERSION_NEWER: Replay build {} is newer than the latest supported build ({}).",
                    replay_build,
                    available_builds.iter().max().unwrap_or(&0)
                );
            } else if is_older {
                bail!(
                    "REPLAY_VERSION_OLDER: Replay build {} is older than the oldest supported build ({}).",
                    replay_build,
                    available_builds.iter().min().unwrap_or(&0)
                );
            } else {
                bail!(
                    "REPLAY_VERSION_UNSUPPORTED: Replay build {} is not supported. Available builds: {:?}",
                    replay_build,
                    available_builds
                );
            }
    }

    info!(build = replay_build, "Loading game data");
    let resources =
        game_data::load_game_resources(game_dir, replay_version).map_err(|e| report!("GAME_DATA_LOAD_FAILED: {e}"))?;
    let vfs = resources.vfs;
    let specs = resources.specs;

    info!("Loading game params");
    let mut game_params = GameMetadataProvider::from_vfs(&vfs)
        .map_err(|e| report!("GAME_PARAMS_FAILED: Failed to load GameParams: {e:?}"))?;
    let mut controller_game_params = GameMetadataProvider::from_vfs(&vfs)
        .map_err(|e| report!("GAME_PARAMS_FAILED: Failed to load GameParams for controller: {e:?}"))?;

    let mo_path = game_data::translations_path(game_dir, replay_build);
    load_translations(&mo_path, &mut game_params, &mut controller_game_params);

    Ok((vfs, specs, game_params, controller_game_params))
}

struct ExtractedMetadata {
    version: String,
    build: u32,
}

fn read_metadata(path: &std::path::Path) -> Option<ExtractedMetadata> {
    let meta_path = path.join("metadata.toml");
    let contents = std::fs::read_to_string(&meta_path).ok()?;
    match contents.parse::<toml::Table>() {
        Ok(table) => Some(ExtractedMetadata {
            version: table.get("version")?.as_str()?.to_string(),
            build: table.get("build")?.as_integer()? as u32,
        }),
        Err(e) => {
            warn!(path = %meta_path.display(), error = %e, "Failed to parse metadata.toml");
            None
        }
    }
}

/// Resolve the extracted data directory. If the user passed a parent directory
/// containing version subdirectories (e.g. `15.1.0_11965230/`), auto-detect the
/// right one. If they passed the version dir itself, use it directly.
fn resolve_extracted_dir(path: &std::path::Path, replay_version: &Version) -> Result<PathBuf, Report> {
    if !path.exists() {
        bail!("EXTRACTED_DIR_MISSING: Extracted data directory does not exist: {}", path.display());
    }

    let replay_build =
        replay_version.build_number().ok_or_else(|| report!("replay version carries no build number"))?;

    // If the path itself contains metadata.toml, it's already the version dir
    if let Some(meta) = read_metadata(path) {
        if meta.build != replay_build {
            let tag = if replay_build > meta.build { "REPLAY_VERSION_NEWER" } else { "REPLAY_VERSION_OLDER" };
            bail!(
                "{}: Extracted data is build {} ({}) but replay is build {}. \
                 Entity definitions will not match. Use extracted data for the correct build.",
                tag,
                meta.build,
                meta.version,
                replay_build
            );
        }
        return Ok(path.to_path_buf());
    }

    // Legacy single-build extracted dir without metadata.toml
    if path.join("vfs").is_dir() && !path.join("builds.toml").exists() {
        return Ok(path.to_path_buf());
    }

    // Otherwise, scan for version subdirectories
    let mut candidates: Vec<(PathBuf, ExtractedMetadata)> = Vec::new();
    let entries = std::fs::read_dir(path).attach_with(|| format!("Failed to read directory: {}", path.display()))?;

    for entry in entries.flatten() {
        let sub = entry.path();
        if let Some(meta) = read_metadata(&sub) {
            candidates.push((sub, meta));
        }
    }

    if candidates.is_empty() {
        bail!(
            "EXTRACTED_DATA_NOT_FOUND: No extracted game data found in {}. Expected either a version directory \
             (containing metadata.toml or vfs/) or a parent directory \
             containing version subdirectories (e.g. 15.1.0_11965230/).",
            path.display()
        );
    }

    // Try to match by build number first
    if let Some(matched) = candidates.iter().find(|(_, m)| m.build == replay_build) {
        info!("Matched extracted data for build {}: {}", replay_build, matched.0.display());
        return Ok(matched.0.clone());
    }

    // Try version-based fallback via BuildsIndex (supports cross-region replays)
    let builds_path = path.join("builds.toml");
    if builds_path.exists() {
        let version_str = format!("{}.{}.{}", replay_version.major, replay_version.minor, replay_version.patch);
        match wows_data_mgr::builds::BuildsIndex::load(&builds_path) {
            Ok(index) => {
                if let Some((entry, _exact)) = index.resolve_build(replay_build, Some(&version_str)) {
                    let resolved = path.join(&entry.dir);
                    warn!(
                        "No exact data for build {}; using {} (build {})",
                        replay_build, entry.version, entry.build
                    );
                    return Ok(resolved);
                }
            }
            Err(e) => warn!("Failed to load builds.toml at {}: {}", builds_path.display(), e),
        }
    }

    // Also try version prefix match on candidates (legacy dumps without builds.toml)
    let version_str = format!("{}.{}.{}", replay_version.major, replay_version.minor, replay_version.patch);
    if let Some(matched) = candidates.iter().find(|(_, m)| m.version == version_str) {
        warn!("No exact data for build {}; using {} (build {})", replay_build, matched.1.version, matched.1.build);
        return Ok(matched.0.clone());
    }

    // Check if the replay build is newer or older than all candidates
    let is_newer = candidates.iter().all(|(_, m)| replay_build > m.build);
    let is_older = candidates.iter().all(|(_, m)| replay_build < m.build);
    let available: Vec<String> = candidates.iter().map(|(_, m)| format!("{} (build {})", m.version, m.build)).collect();

    if is_newer {
        bail!(
            "REPLAY_VERSION_NEWER: Replay build {} is newer than the latest supported build ({}).",
            replay_build,
            candidates.iter().map(|(_, m)| m.build).max().unwrap_or(0)
        );
    } else if is_older {
        bail!(
            "REPLAY_VERSION_OLDER: Replay build {} is older than the oldest supported build ({}).",
            replay_build,
            candidates.iter().map(|(_, m)| m.build).min().unwrap_or(0)
        );
    } else {
        bail!(
            "REPLAY_VERSION_UNSUPPORTED: Replay build {} is not supported. Available versions in {}: {}",
            replay_build,
            path.display(),
            available.join(", ")
        );
    }
}

/// Load entity specs from a VFS (`scripts/entities.xml` and `scripts/entity_defs/`).
fn load_entity_specs_from_vfs(vfs: &VfsPath) -> Result<Vec<wowsunpack::rpc::entitydefs::EntitySpec>, Report> {
    use std::borrow::Cow;
    use std::io::Read;
    use wowsunpack::data::DataFileWithCallback;
    use wowsunpack::rpc::entitydefs::parse_scripts;

    let loader = DataFileWithCallback::new(move |path: &str| {
        let mut data = Vec::new();
        vfs.join(path)?.open_file()?.read_to_end(&mut data)?;
        Ok(Cow::Owned(data))
    });
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_scripts(&loader))) {
        Ok(res) => res.map_err(|e| report!("ENTITY_SPECS_FAILED: Failed to parse entity specs: {e:?}")),
        Err(_) => bail!("ENTITY_SPECS_FAILED: Entity spec parsing panicked (incomplete or malformed scripts/entity_defs)"),
    }
}

/// Parse `content/GameParams.data` directly from the VFS without requiring an rkyv cache.
fn load_params_from_vfs(vfs: &VfsPath) -> Result<Vec<Param>, Report> {
    use std::io::Read;

    let mut data = Vec::new();
    let entry = vfs
        .join("content/GameParams.data")
        .map_err(|e| report!("GAME_PARAMS_MISSING: Failed to resolve content/GameParams.data in VFS: {e}"))?;
    let mut file = entry
        .open_file()
        .map_err(|e| report!("GAME_PARAMS_MISSING: Failed to open content/GameParams.data in VFS: {e}"))?;
    file.read_to_end(&mut data)
        .map_err(|e| report!("GAME_PARAMS_MISSING: Failed to read content/GameParams.data: {e}"))?;
    if data.is_empty() {
        bail!("GAME_PARAMS_MISSING: content/GameParams.data in VFS is empty");
    }
    GameMetadataProvider::params_from_data(data)
        .map_err(|e| report!("GAME_PARAMS_FAILED: Failed to parse content/GameParams.data: {e:?}"))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Writable fallback path for rebuilt `game_params.rkyv` caches when the dump
/// directory is read-only or content-addressed.
fn local_rkyv_cache_path(extracted_dir: &std::path::Path, build: Option<u32>) -> PathBuf {
    let canonical = std::fs::canonicalize(extracted_dir).unwrap_or_else(|_| extracted_dir.to_path_buf());
    let hash = fnv1a_64(canonical.to_string_lossy().as_bytes());
    let dir_label = extracted_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("build");
    let cache_key = match build {
        Some(b) => format!("{dir_label}_b{b}_{hash:016x}"),
        None => format!("{dir_label}_{hash:016x}"),
    };
    std::env::temp_dir().join("wows-minimap-renderer-cache").join(cache_key).join("game_params.rkyv")
}

/// Write `game_params.rkyv` atomically via a same-directory temp file so
/// concurrent render processes never read a partially written cache.
fn save_rkyv_atomic(path: &std::path::Path, params: &[Param]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("rkyv.{}.tmp", std::process::id()));
    if let Err(e) = wowsunpack::game_params::cache::save(&tmp, params) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // On Windows, rename over an existing file can fail in rare races; remove-and-retry once.
        if path.exists() && std::fs::remove_file(path).is_ok() {
            let retry = std::fs::rename(&tmp, path);
            if retry.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return retry;
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Load `Param` entries from cache (`Dump::derived_path`, build-dir `game_params.rkyv`,
/// or local override cache), or fall back to parsing `content/GameParams.data` from VFS.
fn load_extracted_params(
    extracted_dir: &std::path::Path,
    dump: &wows_data_mgr::Dump,
    vfs: &VfsPath,
    recreate_game_params: bool,
) -> Result<Vec<Param>, Report> {
    let rkyv_path = extracted_dir.join("game_params.rkyv");
    let derived_rkyv = dump.derived_path("game_params.rkyv");
    let override_rkyv = local_rkyv_cache_path(extracted_dir, dump.build());

    if let Some(params) = derived_rkyv
        .as_deref()
        .and_then(wowsunpack::game_params::cache::load)
        .or_else(|| wowsunpack::game_params::cache::load(&rkyv_path))
    {
        info!("Loaded game params from rkyv cache");
        return Ok(params);
    }
    if let Some(params) = wowsunpack::game_params::cache::load(&override_rkyv) {
        info!(path = %override_rkyv.display(), "Loaded game params from local override rkyv cache");
        return Ok(params);
    }

    let had_incompatible =
        derived_rkyv.as_deref().is_some_and(|p| p.exists()) || rkyv_path.exists() || override_rkyv.exists();
    if had_incompatible {
        warn!(
            expected_format = wowsunpack::game_params::cache::FORMAT_VERSION,
            "Existing game_params.rkyv is missing magic or incompatible; falling back to content/GameParams.data from VFS"
        );
    } else {
        info!("game_params.rkyv not found; parsing content/GameParams.data from VFS");
    }

    let params = load_params_from_vfs(vfs)?;
    persist_rebuilt_rkyv(extracted_dir, &rkyv_path, &override_rkyv, &params, recreate_game_params);
    Ok(params)
}

fn persist_rebuilt_rkyv(
    extracted_dir: &std::path::Path,
    rkyv_path: &std::path::Path,
    override_rkyv: &std::path::Path,
    params: &[Param],
    recreate_game_params: bool,
) {
    let is_cas_dir = extracted_dir.join("metadata.toml").exists();
    if recreate_game_params || !is_cas_dir {
        match save_rkyv_atomic(rkyv_path, params) {
            Ok(()) => {
                info!("Wrote {}", rkyv_path.display());
                return;
            }
            Err(e) => {
                warn!(
                    path = %rkyv_path.display(),
                    error = %e,
                    "Could not write game_params.rkyv into extracted directory; writing to local override cache instead"
                );
            }
        }
    }

    match save_rkyv_atomic(override_rkyv, params) {
        Ok(()) => info!("Wrote local override rkyv cache at {}", override_rkyv.display()),
        Err(e) => warn!(
            path = %override_rkyv.display(),
            error = %e,
            "Failed to write local override rkyv cache (continuing with in-memory GameParams)"
        ),
    }
}

/// Load game data from a pre-extracted renderer data directory.
fn load_from_extracted(
    extracted_dir: &std::path::Path,
    _replay_version: &Version,
    recreate_game_params: bool,
) -> Result<LoadedGameData, Report> {
    info!("Loading from extracted directory: {}", extracted_dir.display());

    let dump = wows_data_mgr::Dump::open(extracted_dir);
    if !dump.has_game_files() {
        bail!("EXTRACTED_VFS_MISSING: VFS directory / CAS dump not found: {}", extracted_dir.display());
    }
    let vfs = dump.vfs();

    // Load entity specs from VFS
    info!("Loading entity specs");
    let specs = load_entity_specs_from_vfs(&vfs)?;

    // Load GameParams: prefer rkyv cache (dump or local override), fall back to VFS GameParams.data
    let params = load_extracted_params(extracted_dir, &dump, &vfs, recreate_game_params)?;

    // Build providers with entity specs from the extracted VFS. The replay
    // scan (scan_salvo_flight_times) reads entity defs through the provider's
    // entity_specs(); from_params_no_specs would leave that empty and the
    // packet parser would have no specs to resolve EntityCreate against. This
    // matches the game-dir path, which builds providers via from_vfs.
    let mut game_params = GameMetadataProvider::from_params_with_vfs(params.clone(), &vfs)
        .map_err(|e| report!("GAME_PARAMS_FAILED: Failed to build GameMetadataProvider: {e:?}"))?;
    let mut controller_game_params = GameMetadataProvider::from_params_with_vfs(params, &vfs)
        .map_err(|e| report!("GAME_PARAMS_FAILED: Failed to build controller GameMetadataProvider: {e:?}"))?;

    // Load translations
    let mo_path = dump
        .derived_path("translations/en/LC_MESSAGES/global.mo")
        .unwrap_or_else(|| extracted_dir.join("translations/en/LC_MESSAGES/global.mo"));
    load_translations(&mo_path, &mut game_params, &mut controller_game_params);

    Ok((vfs, specs, game_params, controller_game_params))
}

struct BuildVerifyReport {
    label: String,
    errors: Vec<String>,
    warnings: Vec<String>,
}

fn verify_single_extracted_build(build_dir: &std::path::Path, recreate_game_params: bool) -> BuildVerifyReport {
    let label = build_dir.file_name().and_then(|n| n.to_str()).unwrap_or("build").to_string();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let meta_path = build_dir.join("metadata.toml");
    let parsed_meta = if meta_path.exists() {
        match wows_data_mgr::builds::BuildMetadata::load(&meta_path) {
            Some(m) => Some(m),
            None => {
                errors.push(format!("EXTRACTED_METADATA_INVALID: {} could not be parsed as BuildMetadata", meta_path.display()));
                None
            }
        }
    } else {
        None
    };

    if let Some(ref meta) = parsed_meta
        && meta.has_file_hashes()
        && let Some(base) = build_dir.parent()
    {
        let cas_root = wows_data_mgr::cas::cas_root(base);
        let missing_files: usize = meta.files.values().filter(|h| !wows_data_mgr::cas::object_exists(&cas_root, h)).count();
        if missing_files > 0 {
            errors.push(format!(
                "EXTRACTED_CAS_MISSING: {} file object(s) referenced in metadata.toml are missing from {}",
                missing_files,
                cas_root.display()
            ));
        }
        let missing_derived: usize =
            meta.derived.values().filter(|h| !wows_data_mgr::cas::object_exists(&cas_root, h)).count();
        if missing_derived > 0 {
            warnings.push(format!(
                "{} derived object(s) referenced in metadata.toml are missing from {}",
                missing_derived,
                cas_root.display()
            ));
        }
    }

    let dump = wows_data_mgr::Dump::open(build_dir);
    if !dump.has_game_files() {
        errors.push(format!(
            "EXTRACTED_VFS_MISSING: neither CAS file hashes nor vfs/ directory found in {}",
            build_dir.display()
        ));
        return BuildVerifyReport { label, errors, warnings };
    }

    let vfs = dump.vfs();

    // Verify entity specs (scripts/entities.xml + scripts/entity_defs/*)
    if let Err(e) = load_entity_specs_from_vfs(&vfs) {
        errors.push(format!("{e}"));
    }

    // Verify GameParams cache compatibility or fallback parsability of content/GameParams.data
    let rkyv_path = build_dir.join("game_params.rkyv");
    let derived_rkyv = dump.derived_path("game_params.rkyv");
    let override_rkyv = local_rkyv_cache_path(build_dir, dump.build());
    let has_valid_dump_rkyv = derived_rkyv
        .as_deref()
        .and_then(wowsunpack::game_params::cache::load)
        .is_some()
        || wowsunpack::game_params::cache::load(&rkyv_path).is_some();

    if !has_valid_dump_rkyv {
        let has_override_rkyv = wowsunpack::game_params::cache::load(&override_rkyv).is_some();
        match load_params_from_vfs(&vfs) {
            Ok(params) => {
                if recreate_game_params {
                    persist_rebuilt_rkyv(build_dir, &rkyv_path, &override_rkyv, &params, true);
                } else if !has_override_rkyv {
                    warnings.push(format!(
                        "game_params.rkyv missing or incompatible with cache format v{} (runtime will fall back to content/GameParams.data; pass --recreate-game-params or run wows-data-mgr refresh-derived)",
                        wowsunpack::game_params::cache::FORMAT_VERSION
                    ));
                }
            }
            Err(e) => errors.push(format!("{e}")),
        }
    }

    // Verify constants.json if present
    let constants_path = build_dir.join("constants.json");
    if constants_path.exists() {
        match std::fs::read_to_string(&constants_path) {
            Ok(text) => {
                if let Err(e) = serde_json::from_str::<serde_json::Value>(&text) {
                    errors.push(format!("CONSTANTS_INVALID: {} failed JSON parse: {e}", constants_path.display()));
                }
            }
            Err(e) => errors.push(format!("CONSTANTS_INVALID: failed to read {}: {e}", constants_path.display())),
        }
    } else {
        warnings.push("constants.json not found (using VFS/built-in game constants)".to_string());
    }

    // Verify translations
    let mo_path = dump
        .derived_path("translations/en/LC_MESSAGES/global.mo")
        .unwrap_or_else(|| build_dir.join("translations/en/LC_MESSAGES/global.mo"));
    if mo_path.exists() {
        match File::open(&mo_path).map_err(Report::from).and_then(|f| {
            gettext::Catalog::parse(f).map_err(|e| report!("{e:?}"))
        }) {
            Ok(_) => {}
            Err(e) => errors.push(format!("TRANSLATIONS_INVALID: {} failed to parse: {e}", mo_path.display())),
        }
    } else {
        warnings.push("translations/en/LC_MESSAGES/global.mo not found (ship names may be missing)".to_string());
    }

    // Check fonts and maps presence
    let has_fonts = vfs
        .join("gui/fonts")
        .ok()
        .and_then(|d| d.read_dir().ok())
        .is_some_and(|mut it| it.next().is_some());
    if !has_fonts {
        warnings.push("gui/fonts missing or empty in VFS".to_string());
    }
    let has_spaces = vfs
        .join("spaces")
        .ok()
        .and_then(|d| d.read_dir().ok())
        .is_some_and(|mut it| it.next().is_some());
    if !has_spaces {
        warnings.push("spaces/ missing or empty in VFS".to_string());
    }

    BuildVerifyReport { label, errors, warnings }
}

/// Validate all builds under `--extracted-dir` (or a single build directory) and report issues.
fn verify_extracted_dir(path: &std::path::Path, recreate_game_params: bool) -> Result<(), Report> {
    if !path.exists() {
        bail!("EXTRACTED_DIR_MISSING: Extracted data directory does not exist: {}", path.display());
    }

    let mut top_errors: Vec<String> = Vec::new();
    let build_dirs: Vec<PathBuf> = if path.join("metadata.toml").exists()
        || (path.join("vfs").is_dir() && !path.join("builds.toml").exists())
    {
        vec![path.to_path_buf()]
    } else {
        let builds_path = path.join("builds.toml");
        if builds_path.exists() {
            match wows_data_mgr::builds::BuildsIndex::load(&builds_path) {
                Ok(index) => {
                    for entry in &index.builds {
                        let expected = path.join(&entry.dir);
                        if !expected.is_dir() {
                            top_errors.push(format!(
                                "EXTRACTED_DATA_NOT_FOUND: builds.toml lists '{}' (build {}), but directory {} does not exist",
                                entry.dir,
                                entry.build,
                                expected.display()
                            ));
                        }
                    }
                }
                Err(e) => {
                    top_errors.push(format!("EXTRACTED_INDEX_INVALID: Failed to parse {}: {e}", builds_path.display()));
                }
            }
        }

        let mut dirs: Vec<PathBuf> = std::fs::read_dir(path)
            .attach_with(|| format!("Failed to read directory: {}", path.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && !matches!(
                        p.file_name().and_then(|n| n.to_str()),
                        Some("common" | "vfs_common" | "scripts")
                    )
            })
            .collect();
        dirs.sort();
        dirs
    };

    if build_dirs.is_empty() && top_errors.is_empty() {
        bail!("EXTRACTED_DATA_NOT_FOUND: No extracted build directories found in {}", path.display());
    }

    let mut total_errors = top_errors.len();
    for err in &top_errors {
        eprintln!("FAIL [index]: {err}");
    }

    for dir in &build_dirs {
        let rep = verify_single_extracted_build(dir, recreate_game_params);
        total_errors += rep.errors.len();
        if rep.errors.is_empty() && rep.warnings.is_empty() {
            println!("OK   {}", rep.label);
        } else if rep.errors.is_empty() {
            println!("WARN {}", rep.label);
        } else {
            println!("FAIL {}", rep.label);
        }
        for w in &rep.warnings {
            println!("  warn: {w}");
        }
        for e in &rep.errors {
            eprintln!("  error: {e}");
        }
    }

    if total_errors > 0 {
        bail!(
            "EXTRACTED_VERIFICATION_FAILED: Verification failed with {} error(s) across {} build(s)",
            total_errors,
            build_dirs.len()
        );
    }

    println!("Verified {} extracted build(s) cleanly.", build_dirs.len());
    Ok(())
}

fn load_translations(
    mo_path: &std::path::Path,
    game_params: &mut GameMetadataProvider,
    controller_game_params: &mut GameMetadataProvider,
) {
    if mo_path.exists() {
        if let Ok(file) = File::open(mo_path)
            && let Ok(catalog) = gettext::Catalog::parse(file)
        {
            game_params.set_translations(catalog);
            if let Ok(file2) = File::open(mo_path)
                && let Ok(catalog2) = gettext::Catalog::parse(file2)
            {
                controller_game_params.set_translations(catalog2);
            }
        } else {
            warn!(path = ?mo_path, "Failed to parse translations");
        }
    } else {
        warn!(path = ?mo_path, "Translations not found, ship names will be unavailable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            use std::sync::atomic::AtomicU64;
            use std::sync::atomic::Ordering;
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}_{}_{id}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolve_extracted_dir_reports_structured_errors_and_legacy_vfs() {
        let missing = std::env::temp_dir().join("nonexistent_wows_extracted_dir_12345");
        let v11 = Version::from_client_exe("15,11,0,13699633");
        let err = resolve_extracted_dir(&missing, &v11).unwrap_err().to_string();
        assert!(err.contains("EXTRACTED_DIR_MISSING"), "{err}");

        let tmp = TempDirGuard::new("minimap_resolve_test");
        let empty = tmp.0.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = resolve_extracted_dir(&empty, &v11).unwrap_err().to_string();
        assert!(err.contains("EXTRACTED_DATA_NOT_FOUND"), "{err}");

        // Legacy single-build dir (vfs/ without metadata.toml) resolves directly
        let legacy = tmp.0.join("legacy_build");
        std::fs::create_dir_all(legacy.join("vfs")).unwrap();
        assert_eq!(resolve_extracted_dir(&legacy, &v11).unwrap(), legacy);

        // Single-build dir with metadata.toml emits REPLAY_VERSION_NEWER / OLDER on mismatch
        let single = tmp.0.join("15.10.0_13533378");
        std::fs::create_dir_all(&single).unwrap();
        std::fs::write(single.join("metadata.toml"), "version = \"15.10.0\"\nbuild = 13533378\n").unwrap();
        let err_newer = resolve_extracted_dir(&single, &v11).unwrap_err().to_string();
        assert!(err_newer.contains("REPLAY_VERSION_NEWER"), "{err_newer}");

        let v09 = Version::from_client_exe("15,9,0,13357625");
        let err_older = resolve_extracted_dir(&single, &v09).unwrap_err().to_string();
        assert!(err_older.contains("REPLAY_VERSION_OLDER"), "{err_older}");
    }

    #[test]
    fn load_extracted_params_prefers_override_cache_when_dump_rkyv_is_stale() {
        let tmp = TempDirGuard::new("minimap_rkyv_override");
        let build_dir = tmp.0.join("15.11.0_13699633");
        std::fs::create_dir_all(build_dir.join("vfs/content")).unwrap();
        std::fs::write(build_dir.join("metadata.toml"), "version = \"15.11.0\"\nbuild = 13699633\n").unwrap();
        // Write an incompatible pre-versioned/stale header in the dump dir
        std::fs::write(build_dir.join("game_params.rkyv"), b"WUGP\x0c\x00\x00\x00stale").unwrap();

        // Populate local override cache with a valid empty WUGP cache
        let override_path = local_rkyv_cache_path(&build_dir, Some(13699633));
        let _override_guard = TempDirGuard(override_path.parent().unwrap().to_path_buf());
        save_rkyv_atomic(&override_path, &[]).unwrap();

        let dump = wows_data_mgr::Dump::open(&build_dir);
        let vfs = dump.vfs();
        let params = load_extracted_params(&build_dir, &dump, &vfs, false).unwrap();
        assert!(params.is_empty());
    }

    #[test]
    fn load_extracted_params_reports_missing_game_params_data_when_cache_incompatible() {
        let tmp = TempDirGuard::new("minimap_rkyv_missing_gp");
        let build_dir = tmp.0.join("15.11.0_13699633");
        std::fs::create_dir_all(build_dir.join("vfs")).unwrap();
        std::fs::write(build_dir.join("game_params.rkyv"), b"WUGP\x0c\x00\x00\x00stale").unwrap();

        let dump = wows_data_mgr::Dump::open(&build_dir);
        let vfs = dump.vfs();
        let err = load_extracted_params(&build_dir, &dump, &vfs, false).unwrap_err().to_string();
        assert!(err.contains("GAME_PARAMS_MISSING"), "{err}");
    }

    #[test]
    fn verify_single_extracted_build_catches_missing_files_and_accepts_valid_layout() {
        let tmp = TempDirGuard::new("minimap_verify_build");
        let build_dir = tmp.0.join("15.11.0_13699633");
        std::fs::create_dir_all(build_dir.join("vfs/scripts/entity_defs")).unwrap();
        std::fs::create_dir_all(build_dir.join("vfs/content")).unwrap();

        // Missing entities.xml and GameParams.data -> errors
        let bad = verify_single_extracted_build(&build_dir, false);
        assert!(!bad.errors.is_empty());
        assert!(bad.errors.iter().any(|e| e.contains("ENTITY_SPECS_FAILED")));
        assert!(bad.errors.iter().any(|e| e.contains("GAME_PARAMS_MISSING")));

        // Provide minimal valid alias.xml, entities.xml, valid empty rkyv cache, and non-empty GameParams.data
        std::fs::write(build_dir.join("vfs/scripts/entity_defs/alias.xml"), "<root/>").unwrap();
        std::fs::write(build_dir.join("vfs/scripts/entities.xml"), "<root><ClientServerEntities/></root>").unwrap();
        std::fs::write(build_dir.join("vfs/content/GameParams.data"), b"placeholder").unwrap();
        save_rkyv_atomic(&build_dir.join("game_params.rkyv"), &[]).unwrap();
        std::fs::write(build_dir.join("constants.json"), "{invalid").unwrap();

        let bad_json = verify_single_extracted_build(&build_dir, false);
        assert!(bad_json.errors.iter().any(|e| e.contains("CONSTANTS_INVALID")));

        std::fs::write(build_dir.join("constants.json"), "{}").unwrap();
        let ok = verify_single_extracted_build(&build_dir, false);
        assert!(ok.errors.is_empty(), "unexpected errors: {:?}", ok.errors);
    }
}
