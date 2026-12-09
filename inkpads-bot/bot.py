import asyncio
import logging
import os
import socket
import sys
import uuid
from pathlib import Path
from typing import Optional

import aiohttp
import discord
from discord import app_commands
from discord.ext import commands
from dotenv import load_dotenv

from cb_bridge import (
    build_telemetry_dict,
    dispatch_direct_cb_bridge,
    dispatch_legacy_webhook_telemetry,
)
from legacy_kots import (
    LegacyKotsCog,
    LegacyKotsConfig,
    is_safe_external_url as _legacy_is_safe_external_url,
)
from media_utils import (
    cleanup_stale_temp_files as _cleanup_stale_temp_files,
    recompress_video_if_needed as _media_recompress_video_if_needed,
    run_subprocess_with_timeout as _run_subprocess_with_timeout,
)
from replay_meta import (
    CN_TEAM_TAGS,
    MAP_DISPLAY_NAMES,
    MAX_REPLAY_HEADER_BYTES,
    classify_match_context,
    classify_renderer_error,
    clean_ship_name,
    extract_map_name,
    extract_match_result,
    extract_self_player,
    extract_ship_name,
    extract_team_alpha,
    extract_team_bravo,
    extract_winning_team,
    format_date_time,
    get_battle_type_title,
    get_game_mode_display_name,
    get_map_display_name,
    get_opponent_clan,
    get_originating_player_display,
    get_supported_versions,
    get_team_clans,
    load_game_versions_toml,
    parse_replay_header,
    parse_version_string,
    resolve_match_outcome,
    resolve_render_embed_data,
    translate_cn_team_tag,
    validate_replay_version,
)

# Load configuration
env_path = Path(__file__).parent / ".env"
load_dotenv(dotenv_path=env_path)
TOKEN = os.getenv("DISCORD_TOKEN")
WOWS_PATH = os.getenv("WOWS_PATH", "C:\\Games\\World_of_Warships")
RENDERER_PATH = os.getenv("RENDERER_PATH")


def find_extracted_dir():
    env_dir = os.getenv("WOWS_EXTRACTED_DIR")
    if env_dir and Path(env_dir).exists():
        return str(Path(env_dir).resolve())
    candidates = [
        Path(__file__).parent.parent / "game_data" / "extracted",
        Path(__file__).parent / "game_data" / "extracted",
        Path("game_data/extracted").resolve(),
    ]
    for c in candidates:
        if c.exists() and c.is_dir():
            return str(c.resolve())
    return None


WOWS_EXTRACTED_DIR = find_extracted_dir()
RENDERER_FONT_PATH = os.getenv("RENDERER_FONT_PATH")
FORCE_CPU = os.getenv("FORCE_CPU", "false").lower() in ("true", "1", "yes")
RENDERER_CODEC = os.getenv("RENDERER_CODEC")
ENABLE_INKPADS_LAYOUT = os.getenv("ENABLE_INKPADS_LAYOUT", "false").lower() in ("true", "1", "yes")
ENABLE_INVITE_COMMAND = os.getenv("ENABLE_INVITE_COMMAND", "true").lower() in ("true", "1", "yes")
BOT_INVITE_URL = os.getenv("BOT_INVITE_URL", "").strip() or None
TOURNAMENT_LISTEN_CHANNEL_ID = os.getenv("TOURNAMENT_LISTEN_CHANNEL_ID")
TOURNAMENT_ROSTER_PATH = os.getenv("TOURNAMENT_ROSTER_PATH")
DEV_GUILD_IDS = {int(g.strip()) for g in os.getenv("DEV_GUILD_IDS", "").split(",") if g.strip().isdigit()}

LAYOUT_CHOICES = [
    app_commands.Choice(name="A: Default (16:10)", value="A"),
    app_commands.Choice(name="B: Widescreen (16:9)", value="B"),
]
if ENABLE_INKPADS_LAYOUT:
    LAYOUT_CHOICES.append(app_commands.Choice(name="C: InkPads (Clan Battles)", value="C"))
LAYOUT_CHOICES.append(app_commands.Choice(name="D: KOTS (Dual Render)", value="D"))

# Clan Battles Bridge Configuration (Direct HTTP preflight + ingest, with legacy webhook fallback)
ENABLE_CB_BRIDGE = os.getenv("ENABLE_CB_BRIDGE", "false").lower() in ("true", "1", "yes")
ENABLE_SMART_PRODUCER = os.getenv("ENABLE_SMART_PRODUCER", "false").lower() in ("true", "1", "yes")
INKPADS_BRIDGE_URL = os.getenv("INKPADS_BRIDGE_URL", "").strip() or None
INKPADS_BRIDGE_SECRET = os.getenv("INKPADS_BRIDGE_SECRET", "").strip()
CB_TELEMETRY_WEBHOOK_URL = os.getenv("CB_TELEMETRY_WEBHOOK_URL")
try:
    CB_BRIDGE_TIMEOUT_SEC = float(os.getenv("CB_BRIDGE_TIMEOUT_SEC", os.getenv("CB_TELEMETRY_TIMEOUT_SEC", "10.0")))
except (ValueError, TypeError):
    CB_BRIDGE_TIMEOUT_SEC = 10.0
try:
    CB_TELEMETRY_TIMEOUT_SEC = float(os.getenv("CB_TELEMETRY_TIMEOUT_SEC", "5.0"))
except (ValueError, TypeError):
    CB_TELEMETRY_TIMEOUT_SEC = 5.0


def find_renderer():
    if RENDERER_PATH:
        p = Path(RENDERER_PATH).resolve()
        if p.exists():
            return p

    suffix = ".exe" if os.name == "nt" else ""
    search_paths = [
        Path(f"minimap_renderer{suffix}"),
        Path(f"../target/release/minimap_renderer{suffix}"),
        Path(f"../minimap_renderer{suffix}"),
        Path(f"../scripts/minimap_renderer{suffix}"),
    ]
    for p in search_paths:
        full_path = (Path(__file__).parent / p).resolve()
        if full_path.exists():
            return full_path
    return None


RENDERER_EXE = find_renderer()
GAME_DIR = Path(WOWS_PATH).resolve()

if hasattr(sys.stdout, "reconfigure"):
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass
logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s %(levelname)-8s %(name)s: %(message)s",
    datefmt="%Y-%m-%d %H:%M:%S",
)
logger = logging.getLogger("InkpadsBot")

TEMP_DIR = (Path(__file__).parent / "temp").resolve()
TEMP_DIR.mkdir(exist_ok=True)

MAX_REPLAY_DOWNLOAD_BYTES = int(os.getenv("MAX_REPLAY_DOWNLOAD_BYTES", str(25 * 1024 * 1024)))
RENDERER_TIMEOUT_SEC = int(os.getenv("RENDERER_TIMEOUT_SEC", "600"))
FFMPEG_TIMEOUT_SEC = int(os.getenv("FFMPEG_TIMEOUT_SEC", "180"))
ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER = (
    os.getenv("ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER", "false").lower() in ("true", "1", "yes")
)
TOURNAMENT_ALLOWED_HOSTS = {
    h.strip().lower() for h in os.getenv("TOURNAMENT_ALLOWED_HOSTS", "").split(",") if h.strip()
}

background_tasks: set = set()

try:
    MAX_CONCURRENT_RENDERS = max(1, int(os.getenv("MAX_CONCURRENT_RENDERS", 1)))
except (ValueError, TypeError):
    MAX_CONCURRENT_RENDERS = 1
render_semaphore: Optional[asyncio.Semaphore] = None
render_queue: list[str] = []


def cleanup_stale_temp_files(max_age_sec: int = 86400) -> int:
    return _cleanup_stale_temp_files(TEMP_DIR, max_age_sec=max_age_sec)


async def is_safe_external_url(url: str) -> tuple[bool, str]:
    return await _legacy_is_safe_external_url(
        url,
        allowed_hosts=TOURNAMENT_ALLOWED_HOSTS,
        getaddrinfo_fn=socket.getaddrinfo,
    )


async def _recompress_video_if_needed(output_path: Path, session_id: str, guild_limit_bytes: int) -> Path:
    return await _media_recompress_video_if_needed(
        output_path,
        session_id,
        guild_limit_bytes,
        temp_dir=TEMP_DIR,
        ffmpeg_timeout_sec=FFMPEG_TIMEOUT_SEC,
        create_subprocess_exec=asyncio.create_subprocess_exec,
    )


class InkpadsBot(commands.Bot):
    def __init__(self):
        intents = discord.Intents.default()
        # Only request privileged message_content intent when legacy KOTS listener is enabled
        intents.message_content = bool(TOURNAMENT_LISTEN_CHANNEL_ID or ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER)
        super().__init__(command_prefix="!", intents=intents)
        self._cached_app_info: Optional[discord.AppInfo] = None
        self._http_session: Optional[aiohttp.ClientSession] = None
        self._initial_sync_done: bool = False
        self.render_semaphore: Optional[asyncio.Semaphore] = None
        self.render_queue = render_queue
        self.background_tasks = background_tasks

    async def setup_hook(self):
        global render_semaphore
        render_semaphore = asyncio.Semaphore(MAX_CONCURRENT_RENDERS)
        self.render_semaphore = render_semaphore
        cleanup_stale_temp_files()
        self._http_session = aiohttp.ClientSession()

        if TOURNAMENT_LISTEN_CHANNEL_ID or ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER:
            cfg = LegacyKotsConfig(
                temp_dir=TEMP_DIR,
                renderer_exe=RENDERER_EXE,
                game_dir=GAME_DIR,
                wows_extracted_dir=WOWS_EXTRACTED_DIR,
                renderer_font_path=RENDERER_FONT_PATH,
                force_cpu=FORCE_CPU,
                renderer_codec=RENDERER_CODEC,
                enable_inkpads_layout=ENABLE_INKPADS_LAYOUT,
                listen_channel_id=TOURNAMENT_LISTEN_CHANNEL_ID,
                allow_unrestricted_listener=ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER,
                allowed_hosts=TOURNAMENT_ALLOWED_HOSTS,
                tournament_roster_path=TOURNAMENT_ROSTER_PATH,
                max_replay_download_bytes=MAX_REPLAY_DOWNLOAD_BYTES,
                renderer_timeout_sec=RENDERER_TIMEOUT_SEC,
                ffmpeg_timeout_sec=FFMPEG_TIMEOUT_SEC,
            )
            await self.add_cog(LegacyKotsCog(self, cfg))
            logger.info("Loaded LegacyKotsCog (tournament listener enabled via env).")

        if not DEV_GUILD_IDS:
            logger.info("Syncing slash commands globally...")
            synced = await self.tree.sync()
            logger.info(f"Synced {len(synced)} commands.")
        else:
            logger.info(f"DEV_GUILD_IDS set ({sorted(DEV_GUILD_IDS)}); skipping global slash command sync.")

        http_session = getattr(self.http, "_HTTPClient__session", None)
        if http_session:
            http_session._timeout = aiohttp.ClientTimeout(
                total=900, connect=None, sock_read=None, sock_connect=60
            )
            logger.info("Adjusted HTTP client session timeout to 900 seconds.")

    async def close(self):
        if self._http_session and not self._http_session.closed:
            await self._http_session.close()
        await super().close()


bot = InkpadsBot()


def build_invite_url(client_id: int) -> str:
    """Build a minimal-permission OAuth2 invite URL for the bot."""
    return discord.utils.oauth_url(
        client_id,
        permissions=discord.Permissions.none(),
        scopes=("bot", "applications.commands"),
    )


async def _resolve_invite_url() -> tuple[Optional[str], Optional[str]]:
    """Return (invite_url, unavailable_reason) respecting portal settings and overrides."""
    if BOT_INVITE_URL:
        return BOT_INVITE_URL, None

    client_id = bot.application_id or (bot.user.id if bot.user else None)
    if not client_id:
        return None, "Bot identity is not ready yet. Please try again in a moment."

    app_info = bot._cached_app_info
    if app_info is None:
        try:
            app_info = await bot.application_info()
            if app_info.bot_public and not app_info.bot_require_code_grant:
                bot._cached_app_info = app_info
        except Exception as e:
            logger.warning(f"Could not fetch application_info; falling back to generated URL: {e}")

    if app_info is not None:
        if not app_info.bot_public:
            return None, "Public invites are currently disabled for this bot by its administrator."
        if app_info.bot_require_code_grant:
            return None, "This bot requires an OAuth2 code grant and cannot be invited via a direct link."

    return build_invite_url(client_id), None


async def _sync_guild_commands(guild: discord.Guild) -> None:
    """Copy and sync global slash commands to a single guild."""
    try:
        if os.getenv("CLEAR_GUILD_COMMANDS", "false").lower() in ("true", "1", "yes"):
            bot.tree.clear_commands(guild=guild)
            await bot.tree.sync(guild=guild)
            logger.info(f"Cleared & synced guild-level slash commands for: {guild.name} ({guild.id})")
        else:
            bot.tree.copy_global_to(guild=guild)
            synced = await bot.tree.sync(guild=guild)
            logger.info(f"Synced {len(synced)} slash commands directly to guild: {guild.name} ({guild.id})")
    except Exception as e:
        logger.warning(f"Could not sync commands for guild {guild.name} ({guild.id}): {e}")


@bot.event
async def on_ready():
    logger.info("--- InkPads Tactical Bot 2.0 Ready ---")
    logger.info(f"Logged in as: {bot.user}")
    logger.info(f"Renderer EXE: {RENDERER_EXE}")
    logger.info("---------------------------------------")

    try:
        await bot.change_presence(
            activity=discord.Activity(type=discord.ActivityType.listening, name="/render")
        )
    except Exception as e:
        logger.warning(f"Could not set bot presence: {e}")

    if ENABLE_INVITE_COMMAND:
        invite_url, unavailable_reason = await _resolve_invite_url()
        if unavailable_reason:
            logger.warning(f"Invite command active, but portal restricts public invites: {unavailable_reason}")
        else:
            logger.info(f"Invite URL ready: {invite_url}")

    if not bot._initial_sync_done:
        bot._initial_sync_done = True
        clear_guild = os.getenv("CLEAR_GUILD_COMMANDS", "false").lower() in ("true", "1", "yes")
        if clear_guild or DEV_GUILD_IDS:
            for guild in bot.guilds:
                if clear_guild or guild.id in DEV_GUILD_IDS:
                    await _sync_guild_commands(guild)

    if not TOURNAMENT_LISTEN_CHANNEL_ID and not ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER:
        logger.info("Legacy KOTS tournament listener is disabled.")

    if ENABLE_CB_BRIDGE and not INKPADS_BRIDGE_URL:
        logger.warning("ENABLE_CB_BRIDGE is true, but INKPADS_BRIDGE_URL is unset; direct CB bridge is inactive.")
    elif (ENABLE_CB_BRIDGE or ENABLE_SMART_PRODUCER) and INKPADS_BRIDGE_URL and not INKPADS_BRIDGE_SECRET:
        logger.warning("INKPADS_BRIDGE_URL is set without INKPADS_BRIDGE_SECRET; direct CB bridge uploads are disabled.")


@bot.event
async def on_guild_join(guild: discord.Guild):
    logger.info(f"Joined new guild: {guild.name} ({guild.id})")
    if guild.id in DEV_GUILD_IDS:
        await _sync_guild_commands(guild)


async def _render_impl(
    interaction: discord.Interaction,
    replay: discord.Attachment,
    red_replay: discord.Attachment = None,
    show_trails: bool = False,
    show_config: bool = False,
    cpu_mode: bool = False,
    layout_preset: app_commands.Choice[str] = None,
):
    try:
        await interaction.response.defer(ephemeral=False)
    except (discord.NotFound, discord.HTTPException) as e:
        if getattr(e, "code", 0) == 10062 or "10062" in str(e):
            logger.error(
                "Failed to defer interaction: Unknown Interaction (Error 10062). "
                "This is usually caused by latency, slow file upload, or your system clock running out of sync with Discord's servers."
            )
        raise e

    if not replay.filename.lower().endswith(".wowsreplay"):
        await interaction.followup.send("The provided file is not a valid .wowsreplay format.", ephemeral=True)
        return
    if red_replay and not red_replay.filename.lower().endswith(".wowsreplay"):
        await interaction.followup.send("The provided secondary file is not a valid .wowsreplay format.", ephemeral=True)
        return

    session_id = str(uuid.uuid4())[:8]
    replay_path = TEMP_DIR / f"{session_id}_green.wowsreplay"
    red_replay_path = TEMP_DIR / f"{session_id}_red.wowsreplay" if red_replay else None
    output_path = TEMP_DIR / f"{session_id}.mp4"

    logger.info(f"[{session_id}] Initiating render pipeline. Primary: {replay.filename}")

    embed = discord.Embed(
        title="Processing Replay",
        description=f"File: {replay.filename}\nStatus: Initializing render engine...",
        color=0x808080,
    )
    if render_semaphore.locked():
        queue_pos = len(render_queue) + 1
        render_queue.append(session_id)
        embed.description = f"File: `{replay.filename}`\n\nStatus: [Queued] Position: {queue_pos}\nWaiting for available resources..."
        await interaction.edit_original_response(embed=embed)
        logger.info(f"[{session_id}] Render request queued at position {queue_pos}.")
    else:
        render_queue.append(session_id)
        await interaction.edit_original_response(embed=embed)

    analyzer_inst = None
    semaphore_acquired = False

    try:
        await render_semaphore.acquire()
        semaphore_acquired = True
        if session_id in render_queue:
            render_queue.remove(session_id)

        embed.description = f"File: `{replay.filename}`\nStatus: Initializing render engine..."
        await interaction.edit_original_response(embed=embed)

        # 1. Download
        await replay.save(replay_path)
        if red_replay:
            await red_replay.save(red_replay_path)

        # 2. Parse header & validate version off event loop
        header = await asyncio.to_thread(parse_replay_header, replay_path)

        version_str = header.get("clientVersionFromExe", "")
        is_supported, err_msg, _is_newer = await asyncio.to_thread(validate_replay_version, version_str)
        if not is_supported:
            logger.warning(f"[{session_id}] Replay version unsupported: {version_str} - {err_msg}")
            embed.title = "Unsupported Version"
            embed.color = 0xE67E22
            embed.description = err_msg
            await interaction.edit_original_response(embed=embed)
            return

        raw_ship = header.get("playerVehicle", "")
        raw_map = header.get("mapName", "") or header.get("mapDisplayName", "")
        raw_dt = header.get("dateTime", "")
        match_group = header.get("matchGroup", "")
        game_type = header.get("gameType", "")
        scenario = header.get("scenario", "")
        logic = header.get("logic", "") or header.get("gameLogic", "")

        mode_name = get_game_mode_display_name(match_group, game_type, scenario, logic)
        ship_name = clean_ship_name(raw_ship)
        map_name = get_map_display_name(raw_map)
        formatted_dt = format_date_time(raw_dt)
        is_clan_battle, is_tournament, is_training = classify_match_context(header)
        is_dual = bool(red_replay)
        opponent_clan = (
            get_opponent_clan(header, min_players=4)
            if (is_clan_battle or is_tournament or is_training or is_dual)
            else ""
        )

        logger.info(f"[{session_id}] Metadata extracted: Mode={mode_name}, Ship={ship_name}, Map={map_name}, Opponent={opponent_clan or 'N/A'}")

        embed.title = "Rendering Minimap"
        embed.color = 0x3498DB

        details = []
        if mode_name and map_name:
            details.append(f"**{mode_name}:** {map_name}")
        elif map_name:
            details.append(f"**Map:** {map_name}")
        if not is_dual and ship_name:
            details.append(f"**Ship:** {ship_name}")
        if formatted_dt:
            details.append(f"**Date:** {formatted_dt}")
        if opponent_clan:
            details.append(f"**Opponent:** [{opponent_clan}]")
        info_line = " | ".join(details)

        embed.description = f"{info_line}\n\nStatus: [░░░░░░░░░░] 0%\nRendering..."
        await interaction.edit_original_response(embed=embed)

        # 3. Build CLI command
        guild_limit_bytes = 10 * 1024 * 1024
        if interaction.guild:
            guild_limit_bytes = max(interaction.guild.filesize_limit, guild_limit_bytes)
        target_size_mib = int((guild_limit_bytes * 0.95) / (1024 * 1024))

        cmd = [str(RENDERER_EXE)]
        if WOWS_EXTRACTED_DIR:
            cmd.extend(["--extracted-dir", WOWS_EXTRACTED_DIR])
        else:
            cmd.extend(["-g", str(GAME_DIR)])
        codec = RENDERER_CODEC.lower() if RENDERER_CODEC and RENDERER_CODEC.lower() in ("h264", "h265", "av1") else None
        if not codec:
            codec = "h264" if (cpu_mode or FORCE_CPU) else "h265"
        cmd.extend(["-o", str(output_path), "--max-size-mib", str(target_size_mib), "--codec", codec])
        if RENDERER_FONT_PATH:
            cmd.extend(["--font", RENDERER_FONT_PATH])
        cmd.append(str(replay_path))

        if red_replay:
            cmd.extend(["--red-replay", str(red_replay_path)])
        if show_trails:
            cmd.append("--show-trails")
        if show_config:
            cmd.append("--show-ship-config")
        if cpu_mode or FORCE_CPU:
            cmd.append("--cpu")

        preset_val = layout_preset.value if layout_preset else ("D" if red_replay else "A")
        if preset_val == "D":
            cmd.append("--kots-layout")
        elif preset_val == "A":
            cmd.extend(["--discord-layout", "--stats-panel-width", "720"])
        elif preset_val == "B":
            cmd.extend(["--discord-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
        elif preset_val == "C":
            cmd.extend(["--inkpads-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])

        # 4. Render
        process = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)

        async def update_progress():
            try:
                for i in range(1, 10):
                    await asyncio.sleep(12)
                    bar = "█" * i + "░" * (10 - i)
                    embed.description = f"{info_line}\n\nStatus: [{bar}] {i * 10}%\nRendering..."
                    try:
                        await asyncio.shield(interaction.edit_original_response(embed=embed))
                    except Exception as exc:
                        logger.warning(f"[{session_id}] Transient error during progress embed update (ignored): {exc}")
            except asyncio.CancelledError:
                pass

        prog_task = asyncio.create_task(update_progress())
        timed_out = False
        try:
            stdout, stderr = await asyncio.wait_for(process.communicate(), timeout=RENDERER_TIMEOUT_SEC)
        except asyncio.TimeoutError:
            timed_out = True
            logger.error(f"[{session_id}] Renderer process timed out after {RENDERER_TIMEOUT_SEC}s; killing.")
            try:
                process.kill()
            except ProcessLookupError:
                pass
            await process.wait()
            stdout, stderr = b"", b""
        finally:
            prog_task.cancel()
            try:
                await prog_task
            except asyncio.CancelledError:
                pass

        if timed_out:
            embed.title = "Render Timed Out"
            embed.color = 0xE74C3C
            embed.description = f"The render exceeded the {RENDERER_TIMEOUT_SEC}s timeout and was aborted."
            await interaction.edit_original_response(embed=embed)
            return

        if process.returncode == 0:
            logger.info(f"[{session_id}] Renderer output:\n{stderr.decode('utf-8', errors='ignore')}")
            output_path = await _recompress_video_if_needed(output_path, session_id, guild_limit_bytes)

            # 6. Extract exact clan metadata via analyzer if Clan Battle (off event loop)
            analyzer_f_clan = None
            analyzer_e_clan = None
            analyzer_result = None
            if is_clan_battle and not is_tournament and not is_training:
                try:
                    from analyzer import ReplayAnalyzer

                    def _run_analyzer_sync():
                        inst = ReplayAnalyzer(str(replay_path))
                        inst.run()
                        return inst

                    analyzer_inst = await asyncio.to_thread(_run_analyzer_sync)
                    meta = analyzer_inst.get_metadata()
                    enemy_clan_tag = meta.get("enemy_clan")
                    friendly_clan_tag = meta.get("friendly_clan")
                    analyzer_result = meta.get("result")
                    if enemy_clan_tag and enemy_clan_tag != "Unknown":
                        opponent_clan = enemy_clan_tag
                        analyzer_e_clan = enemy_clan_tag
                        logger.info(f"[{session_id}] Extracted enemy clan from analyzer stream: [{opponent_clan}]")
                    if friendly_clan_tag and friendly_clan_tag != "Unknown":
                        analyzer_f_clan = friendly_clan_tag
                        logger.info(f"[{session_id}] Extracted friendly clan from analyzer stream: [{friendly_clan_tag}]")
                except Exception as ae:
                    logger.warning(f"[{session_id}] Failed to extract clan telemetry via analyzer: {ae}")

            err_text = stderr.decode("utf-8", errors="ignore") if stderr else ""
            embed_data = resolve_render_embed_data(
                header=header,
                stderr_text=err_text,
                is_dual=is_dual,
                mode_name=mode_name,
                map_name=map_name,
                ship_name=ship_name,
                formatted_dt=formatted_dt,
                opponent_clan=opponent_clan,
                analyzer_f_clan=analyzer_f_clan,
                analyzer_e_clan=analyzer_e_clan,
                analyzer_result=analyzer_result,
            )
            embed_title = embed_data["embed_title"]
            info_line = embed_data["info_line"]
            embed_color = embed_data["embed_color"]
            outcome = embed_data["outcome"]
            winner_name = embed_data["winner_name"]
            f_clan = embed_data["f_clan"]
            e_clan = embed_data["e_clan"]

            # 7. Upload video to Discord
            embed.description = f"{info_line}\n\nStatus: Uploading..."
            await interaction.edit_original_response(embed=embed)

            file = discord.File(output_path, filename=f"tactical_{replay.filename.replace('.wowsreplay', '.mp4')}")
            embed.title = embed_title
            embed.color = embed_color
            embed.description = info_line
            await interaction.edit_original_response(embed=embed, attachments=[file])

            # 8. Non-blocking Clan Battles Bridge (strictly /render official Clan Battles)
            if is_clan_battle and not is_tournament and not is_training:
                bridge_active = ENABLE_CB_BRIDGE or ENABLE_SMART_PRODUCER
                if bridge_active and INKPADS_BRIDGE_URL and INKPADS_BRIDGE_SECRET:
                    try:
                        replay_bytes = await asyncio.to_thread(replay_path.read_bytes)
                        bridge_task = asyncio.create_task(
                            dispatch_direct_cb_bridge(
                                client=interaction.client,
                                bridge_url=INKPADS_BRIDGE_URL,
                                bridge_secret=INKPADS_BRIDGE_SECRET,
                                replay_bytes=replay_bytes,
                                replay_filename=replay.filename,
                                header=header,
                                analyzer_inst=analyzer_inst,
                                outcome=outcome,
                                winner_name=winner_name,
                                friendly_clan=f_clan,
                                enemy_clan=e_clan,
                                map_name=map_name,
                                session_id=session_id,
                                timeout_sec=CB_BRIDGE_TIMEOUT_SEC,
                            )
                        )
                        background_tasks.add(bridge_task)
                        bridge_task.add_done_callback(background_tasks.discard)
                    except Exception as te:
                        logger.debug(f"[{session_id}] Failed to spawn direct CB bridge task: {te}")
                elif ENABLE_SMART_PRODUCER and CB_TELEMETRY_WEBHOOK_URL:
                    try:
                        replay_bytes = await asyncio.to_thread(replay_path.read_bytes)
                        telemetry_task = asyncio.create_task(
                            dispatch_legacy_webhook_telemetry(
                                client=interaction.client,
                                webhook_url=CB_TELEMETRY_WEBHOOK_URL,
                                replay_bytes=replay_bytes,
                                replay_filename=replay.filename,
                                header=header,
                                analyzer_inst=analyzer_inst,
                                outcome=outcome,
                                winner_name=winner_name,
                                friendly_clan=f_clan,
                                enemy_clan=e_clan,
                                map_name=map_name,
                                session_id=session_id,
                                timeout_sec=CB_TELEMETRY_TIMEOUT_SEC,
                            )
                        )
                        background_tasks.add(telemetry_task)
                        telemetry_task.add_done_callback(background_tasks.discard)
                    except Exception as te:
                        logger.debug(f"[{session_id}] Failed to spawn smart telemetry task: {te}")
        else:
            logger.error(f"[{session_id}] Render process failed with code {process.returncode}")
            logger.error(f"STDOUT:\n{stdout.decode('utf-8', errors='ignore')}")
            err_text = stderr.decode("utf-8", errors="ignore")
            logger.error(f"STDERR:\n{err_text}")

            embed_title, embed_color, embed_desc = classify_renderer_error(err_text, process.returncode)
            embed.title = embed_title
            embed.color = embed_color
            embed.description = embed_desc
            await interaction.edit_original_response(embed=embed)

    except Exception:
        logger.exception(f"[{session_id}] Error during render process")
        await interaction.followup.send("An internal error occurred during the render.")
    finally:
        if session_id in render_queue:
            render_queue.remove(session_id)
        try:
            compressed_cleanup = TEMP_DIR / f"{session_id}_compressed.mp4"
            for p in (replay_path, red_replay_path, output_path, compressed_cleanup):
                if p and p.exists():
                    p.unlink()
            logger.info(f"[{session_id}] Cleaned up temp files.")
        except Exception as ce:
            logger.warning(f"[{session_id}] Cleanup failure: {ce}")
        finally:
            if semaphore_acquired and render_semaphore:
                render_semaphore.release()


if FORCE_CPU:
    @bot.tree.command(name="render", description="Render a WoWS replay into a tactical video")
    @app_commands.allowed_installs(guilds=True, users=True)
    @app_commands.allowed_contexts(guilds=True, dms=True, private_channels=True)
    @app_commands.describe(
        replay="The primary (Green) .wowsreplay file",
        red_replay="(Optional) Attach a .wowsreplay file from the opposing team for a dual-render",
        show_trails="Display ship movement trails (heatmap)",
        show_config="Show detection and weapon range circles",
        layout_preset="Layout preset (default: D for dual-render, A for single replay)",
    )
    @app_commands.choices(layout_preset=LAYOUT_CHOICES)
    async def render(
        interaction: discord.Interaction,
        replay: discord.Attachment,
        red_replay: discord.Attachment = None,
        show_trails: bool = False,
        show_config: bool = False,
        layout_preset: app_commands.Choice[str] = None,
    ):
        await _render_impl(
            interaction=interaction,
            replay=replay,
            red_replay=red_replay,
            show_trails=show_trails,
            show_config=show_config,
            cpu_mode=False,
            layout_preset=layout_preset,
        )
else:
    @bot.tree.command(name="render", description="Render a WoWS replay into a tactical video")
    @app_commands.allowed_installs(guilds=True, users=True)
    @app_commands.allowed_contexts(guilds=True, dms=True, private_channels=True)
    @app_commands.describe(
        replay="The primary (Green) .wowsreplay file",
        red_replay="(Optional) Attach a .wowsreplay file from the opposing team for a dual-render",
        show_trails="Display ship movement trails (heatmap)",
        show_config="Show detection and weapon range circles",
        cpu_mode="Use CPU encoding (slower, but safer if GPU is busy)",
        layout_preset="Layout preset (default: D for dual-render, A for single replay)",
    )
    @app_commands.choices(layout_preset=LAYOUT_CHOICES)
    async def render(
        interaction: discord.Interaction,
        replay: discord.Attachment,
        red_replay: discord.Attachment = None,
        show_trails: bool = False,
        show_config: bool = False,
        cpu_mode: bool = False,
        layout_preset: app_commands.Choice[str] = None,
    ):
        await _render_impl(
            interaction=interaction,
            replay=replay,
            red_replay=red_replay,
            show_trails=show_trails,
            show_config=show_config,
            cpu_mode=cpu_mode,
            layout_preset=layout_preset,
        )


@bot.tree.command(name="ping", description="Check bot status")
@app_commands.allowed_installs(guilds=True, users=True)
@app_commands.allowed_contexts(guilds=True, dms=True, private_channels=True)
async def ping(interaction: discord.Interaction):
    await interaction.response.send_message(f"Pong! Latency: {round(bot.latency * 1000)}ms")


if ENABLE_INVITE_COMMAND:
    @bot.tree.command(name="invite", description="Get a link to add the bot to your Discord server")
    @app_commands.allowed_installs(guilds=True, users=True)
    @app_commands.allowed_contexts(guilds=True, dms=True, private_channels=True)
    async def invite(interaction: discord.Interaction):
        """Respond ephemerally with a simple OAuth2 invite link for this bot."""
        invite_url, unavailable_reason = await _resolve_invite_url()
        if unavailable_reason:
            await interaction.response.send_message(unavailable_reason, ephemeral=True)
            return
        await interaction.response.send_message(invite_url, ephemeral=True)


if __name__ == "__main__":
    if not TOKEN:
        print("Error: DISCORD_TOKEN not found in .env file.")
    elif not RENDERER_EXE:
        print("Error: Renderer binary not found!")
        print("Please ensure minimap_renderer.exe is in the same folder or set RENDERER_PATH in .env")
    elif not GAME_DIR.exists():
        print(f"Warning: WoWs path not found at {GAME_DIR}")
        print("The bot will still start, but renders may fail unless a valid path is provided in .env")
        bot.run(TOKEN, log_handler=None)
    else:
        bot.run(TOKEN, log_handler=None)
