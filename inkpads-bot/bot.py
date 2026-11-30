import discord
from discord import app_commands
from discord.ext import commands
import os
import asyncio
import aiohttp
import uuid
import json
import re
import ipaddress
import socket
import time
from urllib.parse import urlparse
from pathlib import Path
from collections import Counter
from typing import Optional, Any, Dict
from dotenv import load_dotenv
import logging

# Load configuration
env_path = Path(__file__).parent / '.env'
load_dotenv(dotenv_path=env_path)
TOKEN = os.getenv('DISCORD_TOKEN')
WOWS_PATH = os.getenv('WOWS_PATH', 'C:\\Games\\World_of_Warships')
# Default to a few likely locations for the renderer
RENDERER_PATH = os.getenv('RENDERER_PATH')
def find_extracted_dir():
    env_dir = os.getenv('WOWS_EXTRACTED_DIR')
    if env_dir and Path(env_dir).exists():
        return str(Path(env_dir).resolve())
    candidates = [
        Path(__file__).parent.parent / 'game_data' / 'extracted',
        Path(__file__).parent / 'game_data' / 'extracted',
        Path('game_data/extracted').resolve()
    ]
    for c in candidates:
        if c.exists() and c.is_dir():
            return str(c.resolve())
    return None

WOWS_EXTRACTED_DIR = find_extracted_dir()
RENDERER_FONT_PATH = os.getenv('RENDERER_FONT_PATH')
FORCE_CPU = os.getenv('FORCE_CPU', 'false').lower() in ('true', '1', 'yes')
RENDERER_CODEC = os.getenv('RENDERER_CODEC')
ENABLE_INKPADS_LAYOUT = os.getenv('ENABLE_INKPADS_LAYOUT', 'false').lower() in ('true', '1', 'yes')
ENABLE_INVITE_COMMAND = os.getenv('ENABLE_INVITE_COMMAND', 'true').lower() in ('true', '1', 'yes')
BOT_INVITE_URL = os.getenv('BOT_INVITE_URL', '').strip() or None
TOURNAMENT_LISTEN_CHANNEL_ID = os.getenv('TOURNAMENT_LISTEN_CHANNEL_ID')
TOURNAMENT_ROSTER_PATH = os.getenv('TOURNAMENT_ROSTER_PATH')
DEV_GUILD_IDS = {int(g.strip()) for g in os.getenv('DEV_GUILD_IDS', '').split(',') if g.strip().isdigit()}

LAYOUT_CHOICES = [
    app_commands.Choice(name="A: Default (16:10)", value="A"),
    app_commands.Choice(name="B: Widescreen (16:9)", value="B"),
]
if ENABLE_INKPADS_LAYOUT:
    LAYOUT_CHOICES.append(app_commands.Choice(name="C: InkPads (Clan Battles)", value="C"))
LAYOUT_CHOICES.append(app_commands.Choice(name="D: KOTS (Dual Render)", value="D"))



# Clan Battles Telemetry Bridge Configuration (Smart Producer - Phase 1)
ENABLE_SMART_PRODUCER = os.getenv('ENABLE_SMART_PRODUCER', 'false').lower() in ('true', '1', 'yes')
CB_TELEMETRY_WEBHOOK_URL = os.getenv('CB_TELEMETRY_WEBHOOK_URL')
try:
    CB_TELEMETRY_TIMEOUT_SEC = float(os.getenv('CB_TELEMETRY_TIMEOUT_SEC', '5.0'))
except (ValueError, TypeError):
    CB_TELEMETRY_TIMEOUT_SEC = 5.0

def find_renderer():
    if RENDERER_PATH:
        p = Path(RENDERER_PATH).resolve()
        if p.exists(): return p
    
    # Auto-detect OS suffix (.exe on Windows, empty on Linux/macOS)
    suffix = '.exe' if os.name == 'nt' else ''
    
    # Common locations relative to bot.py
    search_paths = [
        Path(f'minimap_renderer{suffix}'),
        Path(f'../target/release/minimap_renderer{suffix}'),
        Path(f'../minimap_renderer{suffix}'),
        Path(f'../scripts/minimap_renderer{suffix}')
    ]
    
    for p in search_paths:
        full_path = (Path(__file__).parent / p).resolve()
        if full_path.exists():
            return full_path
    return None

RENDERER_EXE = find_renderer()
GAME_DIR = Path(WOWS_PATH).resolve()

# Logging setup
import sys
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
logger = logging.getLogger('InkpadsBot')

# Setup workspace
TEMP_DIR = (Path(__file__).parent / 'temp').resolve()
TEMP_DIR.mkdir(exist_ok=True)

# Security, size, and timeout guardrails
MAX_REPLAY_DOWNLOAD_BYTES = int(os.getenv('MAX_REPLAY_DOWNLOAD_BYTES', str(25 * 1024 * 1024)))
MAX_REPLAY_HEADER_BYTES = 10 * 1024 * 1024
RENDERER_TIMEOUT_SEC = int(os.getenv('RENDERER_TIMEOUT_SEC', '600'))
FFMPEG_TIMEOUT_SEC = int(os.getenv('FFMPEG_TIMEOUT_SEC', '180'))
ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER = (
    os.getenv('ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER', 'false').lower() in ('true', '1', 'yes')
)
TOURNAMENT_ALLOWED_HOSTS = {
    h.strip().lower() for h in os.getenv('TOURNAMENT_ALLOWED_HOSTS', '').split(',') if h.strip()
}

# Keep strong references to background tasks to prevent garbage collection
background_tasks = set()

# Concurrency Queue
try:
    MAX_CONCURRENT_RENDERS = max(1, int(os.getenv('MAX_CONCURRENT_RENDERS', 1)))
except (ValueError, TypeError):
    MAX_CONCURRENT_RENDERS = 1
render_semaphore = None
render_queue = []

def cleanup_stale_temp_files(max_age_sec: int = 86400) -> int:
    """Remove orphaned temp files older than max_age_sec on startup."""
    removed = 0
    cutoff = time.time() - max_age_sec
    try:
        for p in TEMP_DIR.iterdir():
            if p.is_file():
                try:
                    if p.stat().st_mtime < cutoff:
                        p.unlink()
                        removed += 1
                except Exception:
                    pass
    except Exception:
        pass
    return removed

def _is_public_ip(ip_str: str) -> bool:
    try:
        addr = ipaddress.ip_address(ip_str)
    except ValueError:
        return False
    return not (
        addr.is_private
        or addr.is_loopback
        or addr.is_link_local
        or addr.is_multicast
        or addr.is_reserved
        or addr.is_unspecified
    )

def _check_host_allowlist(hostname: str) -> bool:
    if not TOURNAMENT_ALLOWED_HOSTS:
        return True
    host_l = hostname.lower()
    return any(host_l == allowed or host_l.endswith(f".{allowed}") for allowed in TOURNAMENT_ALLOWED_HOSTS)

async def is_safe_external_url(url: str) -> tuple[bool, str]:
    """Validate an external HTTP(S) URL against scheme, allowlist, and private-IP SSRF checks."""
    if not url or not isinstance(url, str):
        return False, "Empty or invalid URL"
    try:
        parsed = urlparse(url.strip())
    except Exception as exc:
        return False, f"Invalid URL: {exc}"

    if parsed.scheme.lower() not in ("http", "https"):
        return False, f"Unsupported URL scheme: {parsed.scheme}"
    hostname = parsed.hostname
    if not hostname:
        return False, "URL missing hostname"
    if not _check_host_allowlist(hostname):
        return False, f"Host '{hostname}' is not in TOURNAMENT_ALLOWED_HOSTS"

    # Literal IP check
    try:
        ipaddress.ip_address(hostname)
        if not _is_public_ip(hostname):
            return False, f"Disallowed non-public IP address: {hostname}"
        return True, ""
    except ValueError:
        pass

    # Resolve DNS off the event loop and verify every resolved IP is public
    try:
        infos = await asyncio.to_thread(socket.getaddrinfo, hostname, parsed.port or (443 if parsed.scheme == "https" else 80), type=socket.SOCK_STREAM)
    except OSError as exc:
        return False, f"DNS resolution failed for '{hostname}': {exc}"

    ips = {info[4][0] for info in infos if info and len(info) >= 5 and info[4]}
    if not ips:
        return False, f"No addresses resolved for '{hostname}'"
    for ip_str in ips:
        if not _is_public_ip(ip_str):
            return False, f"Host '{hostname}' resolved to disallowed IP '{ip_str}'"
    return True, ""

async def _run_subprocess_with_timeout(cmd: list[str], timeout_sec: int, session_id: str, label: str) -> tuple[int, bytes, bytes]:
    """Run an async subprocess with a hard timeout, killing it cleanly if it hangs."""
    proc = await asyncio.create_subprocess_exec(
        *cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    try:
        stdout, stderr = await asyncio.wait_for(proc.communicate(), timeout=timeout_sec)
        return proc.returncode or 0, stdout or b"", stderr or b""
    except asyncio.TimeoutError:
        logger.error(f"[{session_id}] {label} timed out after {timeout_sec}s; terminating process.")
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        await proc.wait()
        raise TimeoutError(f"{label} timed out after {timeout_sec}s")

async def _recompress_video_if_needed(output_path: Path, session_id: str, guild_limit_bytes: int) -> Path:
    """Recompress output_path with ffmpeg if it exceeds 98% of the guild upload limit."""
    if not output_path.exists() or output_path.stat().st_size <= int(guild_limit_bytes * 0.98):
        return output_path

    logger.info(
        f"[{session_id}] Output size {output_path.stat().st_size} exceeds guild limit threshold "
        f"{int(guild_limit_bytes * 0.98)}. Compressing with ffmpeg..."
    )
    compressed_path = TEMP_DIR / f"{session_id}_compressed.mp4"
    c_proc = None
    try:
        c_proc = await asyncio.create_subprocess_exec(
            "ffmpeg", "-y", "-i", str(output_path),
            "-vcodec", "libx264", "-crf", "22", "-preset", "fast",
            str(compressed_path),
            stdout=asyncio.subprocess.DEVNULL,
            stderr=asyncio.subprocess.PIPE,
        )
        _, c_stderr = await asyncio.wait_for(c_proc.communicate(), timeout=FFMPEG_TIMEOUT_SEC)
        if c_proc.returncode == 0 and compressed_path.exists() and compressed_path.stat().st_size > 0:
            output_path.unlink()
            return compressed_path
        logger.warning(
            f"[{session_id}] ffmpeg exited with code {c_proc.returncode}: "
            f"{(c_stderr or b'').decode('utf-8', errors='ignore')[:300]}"
        )
    except asyncio.TimeoutError:
        logger.warning(f"[{session_id}] ffmpeg recompression timed out after {FFMPEG_TIMEOUT_SEC}s.")
        if c_proc:
            try:
                c_proc.kill()
            except ProcessLookupError:
                pass
            await c_proc.wait()
    except FileNotFoundError:
        logger.warning(f"[{session_id}] ffmpeg not found on system PATH; skipping secondary recompression.")
    except Exception as ff_err:
        logger.warning(f"[{session_id}] ffmpeg recompression failed: {ff_err}")

    if compressed_path.exists():
        try:
            compressed_path.unlink()
        except Exception:
            pass
    return output_path

class InkpadsBot(commands.Bot):
    def __init__(self):
        intents = discord.Intents.default()
        intents.message_content = True
        super().__init__(command_prefix="!", intents=intents)
        self._cached_app_info: Optional[discord.AppInfo] = None
        self._http_session: Optional[aiohttp.ClientSession] = None
        self._initial_sync_done: bool = False

    async def setup_hook(self):
        global render_semaphore
        render_semaphore = asyncio.Semaphore(MAX_CONCURRENT_RENDERS)
        cleanup_stale_temp_files()
        self._http_session = aiohttp.ClientSession()

        # Sync slash commands globally unless DEV_GUILD_IDS restricts syncing to dev guilds
        if not DEV_GUILD_IDS:
            logger.info("Syncing slash commands globally...")
            synced = await self.tree.sync()
            logger.info(f"Synced {len(synced)} commands.")
        else:
            logger.info(f"DEV_GUILD_IDS set ({sorted(DEV_GUILD_IDS)}); skipping global slash command sync.")

        # Adjust session timeout to allow slow connections to upload without timing out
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
        if os.getenv('CLEAR_GUILD_COMMANDS', 'false').lower() in ('true', '1', 'yes'):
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
    logger.info(f'--- InkPads Tactical Bot 2.0 Ready ---')
    logger.info(f'Logged in as: {bot.user}')
    logger.info(f'Renderer EXE: {RENDERER_EXE}')
    logger.info(f'---------------------------------------')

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

    # Optionally clear stale guild commands or sync only to explicit DEV_GUILD_IDS
    if not bot._initial_sync_done:
        bot._initial_sync_done = True
        clear_guild = os.getenv('CLEAR_GUILD_COMMANDS', 'false').lower() in ('true', '1', 'yes')
        if clear_guild or DEV_GUILD_IDS:
            for guild in bot.guilds:
                if clear_guild or guild.id in DEV_GUILD_IDS:
                    await _sync_guild_commands(guild)

    if not TOURNAMENT_LISTEN_CHANNEL_ID and not ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER:
        logger.info("TOURNAMENT_LISTEN_CHANNEL_ID is unset; tournament message listener is disabled.")

@bot.event
async def on_guild_join(guild: discord.Guild):
    logger.info(f"Joined new guild: {guild.name} ({guild.id})")
    if guild.id in DEV_GUILD_IDS:
        await _sync_guild_commands(guild)

@bot.event
async def on_message(message: discord.Message):
    # Ignore messages from self
    if message.author == bot.user:
        return

    # Require TOURNAMENT_LISTEN_CHANNEL_ID unless explicitly opted in
    if TOURNAMENT_LISTEN_CHANNEL_ID:
        try:
            listen_ids = [c.strip() for c in str(TOURNAMENT_LISTEN_CHANNEL_ID).split(',') if c.strip()]
            if str(message.channel.id) not in listen_ids:
                return
        except Exception:
            return
    elif not ALLOW_UNRESTRICTED_TOURNAMENT_LISTENER:
        return

    content = message.content.strip()

    # Also check if JSON is attached as a file
    json_text = content
    if (not json_text or ("{" not in json_text and "replays" not in json_text and "callbackUrl" not in json_text and "callback_url" not in json_text)) and message.attachments:
        for att in message.attachments:
            if att.filename.endswith('.json') or att.content_type == 'application/json':
                try:
                    json_bytes = await att.read()
                    json_text = json_bytes.decode('utf-8', errors='ignore').strip()
                    break
                except Exception:
                    pass

    if not json_text:
        return

    # If TOURNAMENT_LISTEN_CHANNEL_ID is not configured, avoid processing ordinary chat messages
    if not TOURNAMENT_LISTEN_CHANNEL_ID and "{" not in json_text and "replays" not in json_text and "callbackUrl" not in json_text and "callback_url" not in json_text:
        return

    # 1. Check code blocks first
    if "```" in json_text:
        match = re.search(r'```(?:json)?\s*([\s\S]*?)\s*```', json_text)
        if match:
            json_text = match.group(1).strip()

    # 2. Extract outermost JSON object {...}
    if not json_text.startswith("{") and "{" in json_text and "}" in json_text:
        s_idx = json_text.find("{")
        e_idx = json_text.rfind("}")
        if s_idx != -1 and e_idx != -1 and e_idx > s_idx:
            json_text = json_text[s_idx:e_idx + 1]

    # Clean trailing commas (common in JS/JSON payloads) before parsing
    clean_json_text = re.sub(r',\s*([\]}])', r'\1', json_text)
    try:
        data = json.loads(clean_json_text)
    except Exception:
        try:
            data = json.loads(json_text)
        except Exception as e:
            if TOURNAMENT_LISTEN_CHANNEL_ID:
                logger.warning(f"Failed to parse JSON message in tournament channel: {e}. Raw content: {repr(message.content)}")
            return

    callback_url = data.get("callbackUrl") or data.get("callback_url")
    target_channel_id = data.get("targetChannelId") or data.get("target_channel_id")
    replays = data.get("replays", [])

    if not target_channel_id or not replays:
        if TOURNAMENT_LISTEN_CHANNEL_ID:
            logger.warning("Tournament payload missing required fields (targetChannelId, replays)")
        return

    logger.info(f"Received valid tournament render payload for target channel {target_channel_id} with {len(replays)} replays.")

    # Schedule background task to process tournament render
    task = asyncio.create_task(process_tournament_render(message, callback_url, target_channel_id, replays, data=data))
    background_tasks.add(task)
    task.add_done_callback(background_tasks.discard)

async def process_tournament_render(message: discord.Message, callback_url: str, target_channel_id: str, replays: list, data: dict = None):
    if not isinstance(data, dict):
        data = {}
    session_id = str(uuid.uuid4())[:8]
    logger.info(f"[{session_id}] Starting tournament render execution.")

    try:
        t_id = int(str(target_channel_id).strip())
    except (ValueError, TypeError):
        logger.error(f"[{session_id}] Invalid target channel ID format: {target_channel_id}")
        return

    target_channel = bot.get_channel(t_id)
    if not target_channel:
        try:
            target_channel = await bot.fetch_channel(t_id)
        except Exception as e:
            logger.error(f"[{session_id}] Could not resolve target channel {target_channel_id}: {e}")
            return

    green_path = None
    red_path = None
    roster_path = None
    output_path = TEMP_DIR / f"{session_id}.mp4"

    async def _notify_failure(reason: str):
        try:
            await message.remove_reaction("⏳", bot.user)
        except Exception:
            pass
        try:
            await message.add_reaction("❌")
        except Exception:
            pass
        if target_channel:
            try:
                err_embed = discord.Embed(
                    title="Tournament Render Failed",
                    description=f"**Error:** {reason}",
                    color=0xE74C3C
                )
                await target_channel.send(embed=err_embed)
            except Exception as se:
                logger.warning(f"[{session_id}] Could not post failure embed to target channel: {se}")

    try:
        try:
            await message.add_reaction("⏳")
        except Exception:
            pass

        if callback_url:
            cb_safe, cb_reason = await is_safe_external_url(callback_url)
            if not cb_safe:
                logger.warning(f"[{session_id}] Ignoring unsafe callbackUrl '{callback_url}': {cb_reason}")
                callback_url = None

        async def _get_http_session() -> tuple[aiohttp.ClientSession, bool]:
            if bot._http_session and not bot._http_session.closed:
                return bot._http_session, False
            return aiohttp.ClientSession(), True

        http_session, owns_session = await _get_http_session()
        try:
            async def _download_replay(idx: int, rdata: Any) -> tuple[int, Optional[Path]]:
                if isinstance(rdata, str):
                    url = rdata
                    tag = ""
                elif isinstance(rdata, dict):
                    url = rdata.get("replay") or rdata.get("url") or rdata.get("replay_url") or rdata.get("download_url") or rdata.get("file")
                    tag = str(rdata.get("tag", "")).upper()
                else:
                    return idx, None

                if not url:
                    return idx, None

                safe, reason = await is_safe_external_url(url)
                if not safe:
                    logger.error(f"[{session_id}] Rejected replay URL '{url}': {reason}")
                    return idx, None

                role = 'green' if idx == 0 else 'red'
                dest_path = TEMP_DIR / f"{session_id}_{role}.wowsreplay"
                logger.info(f"[{session_id}] Downloading replay [{tag or role}] from {url}...")
                headers = {"User-Agent": "InkPads-Bot/1.0 (minimap-renderer)"}
                try:
                    current_url = url
                    for _redirect in range(4):
                        async with http_session.get(
                            current_url,
                            headers=headers,
                            timeout=aiohttp.ClientTimeout(total=120),
                            allow_redirects=False,
                        ) as resp:
                            if resp.status in (301, 302, 303, 307, 308):
                                loc = resp.headers.get("Location")
                                if not loc:
                                    return idx, None
                                ok, r_reason = await is_safe_external_url(loc)
                                if not ok:
                                    logger.error(f"[{session_id}] Rejected redirect URL '{loc}': {r_reason}")
                                    return idx, None
                                current_url = loc
                                continue
                            if resp.status != 200:
                                logger.error(f"[{session_id}] Failed to download replay from {current_url}: status {resp.status}")
                                return idx, None

                            content_length = resp.headers.get("Content-Length")
                            if content_length and content_length.isdigit() and int(content_length) > MAX_REPLAY_DOWNLOAD_BYTES:
                                logger.error(f"[{session_id}] Replay Content-Length {content_length} exceeds limit {MAX_REPLAY_DOWNLOAD_BYTES}.")
                                return idx, None

                            buf = bytearray()
                            async for chunk in resp.content.iter_chunked(65536):
                                buf.extend(chunk)
                                if len(buf) > MAX_REPLAY_DOWNLOAD_BYTES:
                                    logger.error(f"[{session_id}] Replay download exceeded {MAX_REPLAY_DOWNLOAD_BYTES} bytes.")
                                    return idx, None

                            if len(buf) < 1000:
                                logger.error(f"[{session_id}] Replay payload from {current_url} is suspiciously small ({len(buf)} bytes).")
                                return idx, None
                            await asyncio.to_thread(dest_path.write_bytes, bytes(buf))
                            return idx, dest_path
                    logger.error(f"[{session_id}] Too many redirects downloading replay from {url}")
                    return idx, None
                except Exception as dl_err:
                    logger.error(f"[{session_id}] Exception downloading replay from {url}: {dl_err}")
                    return idx, None

            # Download primary and secondary replays concurrently (limit to first 2)
            download_tasks = [_download_replay(idx, r) for idx, r in enumerate(replays[:2])]
            results = await asyncio.gather(*download_tasks)
            for idx, path in results:
                if idx == 0:
                    green_path = path
                elif idx == 1:
                    red_path = path
        finally:
            if owns_session:
                await http_session.close()

        if not green_path or not green_path.exists():
            logger.error(f"[{session_id}] Primary replay download failed or empty.")
            await _notify_failure("Failed to download primary replay file from URL.")
            return

        # Pre-flight header inspection & version validation
        header = await asyncio.to_thread(parse_replay_header, green_path)
        if not header:
            logger.error(f"[{session_id}] Primary replay {green_path} header is corrupted or unreadable.")
            await _notify_failure("Primary replay file header is corrupted or unreadable.")
            return

        version_str = header.get("clientVersionFromExe", "")
        is_supported, err_msg, is_newer = await asyncio.to_thread(validate_replay_version, version_str)
        if not is_supported:
            logger.warning(f"[{session_id}] Replay version unsupported: {version_str} - {err_msg}")
            await _notify_failure(err_msg or f"Replay version {version_str} is not supported.")
            return

        # Validate secondary (red) replay if present
        if red_path and red_path.exists():
            red_header = await asyncio.to_thread(parse_replay_header, red_path)
            if not red_header:
                logger.warning(f"[{session_id}] Red replay {red_path} is invalid/corrupt. Falling back to single perspective.")
                try:
                    red_path.unlink()
                except Exception:
                    pass
                red_path = None
            else:
                red_version = red_header.get("clientVersionFromExe", "")
                if red_version != version_str:
                    logger.warning(f"[{session_id}] Version mismatch between green ({version_str}) and red ({red_version}) replay. Falling back to single perspective.")
                    try:
                        red_path.unlink()
                    except Exception:
                        pass
                    red_path = None

        # Queue tracking
        render_queue.append(session_id)
        try:
            # Acquire semaphore for rendering
            await render_semaphore.acquire()
        finally:
            if session_id in render_queue:
                render_queue.remove(session_id)

        try:
            # Check if payload contains tournament roster data (e.g. PA account ID mappings in replays, or global teams)
            has_roster = any(isinstance(r, dict) and (r.get("players") or r.get("tag")) for r in replays)
            if not has_roster and isinstance(data, dict):
                has_roster = bool(data.get("players") or data.get("teams") or data.get("clans") or data.get("roster"))

            if has_roster:
                roster_path = TEMP_DIR / f"{session_id}_roster.json"
                try:
                    roster_path.write_text(json.dumps(data, indent=2), encoding="utf-8")
                    logger.info(f"[{session_id}] Serialized tournament roster mapping to {roster_path}")
                except Exception as r_err:
                    logger.warning(f"[{session_id}] Failed to write temporary roster JSON: {r_err}")
                    roster_path = None

            # Build CLI command
            cmd = [str(RENDERER_EXE)]
            if WOWS_EXTRACTED_DIR:
                cmd.extend(["--extracted-dir", WOWS_EXTRACTED_DIR])
            else:
                cmd.extend(["-g", str(GAME_DIR)])

            if roster_path and roster_path.exists():
                cmd.extend(["--roster-json", str(roster_path)])
            elif TOURNAMENT_ROSTER_PATH and Path(TOURNAMENT_ROSTER_PATH).exists():
                cmd.extend(["--roster-json", str(TOURNAMENT_ROSTER_PATH)])

            # Dynamic guild upload size handling with safety margin
            guild_limit_bytes = 10 * 1024 * 1024
            if getattr(target_channel, "guild", None):
                guild_limit_bytes = max(getattr(target_channel.guild, "filesize_limit", guild_limit_bytes), guild_limit_bytes)
            default_max_size_mib = max(8, int((guild_limit_bytes * 0.95) / (1024 * 1024)))
            custom_size_mib = data.get("max_size_mib") or data.get("maxSizeMib")
            target_size_mib = default_max_size_mib
            if custom_size_mib is not None:
                try:
                    target_size_mib = max(1, int(custom_size_mib))
                except (ValueError, TypeError):
                    logger.warning(f"[{session_id}] Invalid custom max_size_mib '{custom_size_mib}'; using default {default_max_size_mib}")

            codec = data.get("codec") or RENDERER_CODEC
            if codec and str(codec).lower() in ("h264", "h265", "av1"):
                codec = str(codec).lower()
            else:
                codec = "h264" if FORCE_CPU else "h265"

            cmd.extend(["-o", str(output_path), "--max-size-mib", str(target_size_mib), "--codec", codec])
            if RENDERER_FONT_PATH:
                cmd.extend(["--font", RENDERER_FONT_PATH])
            if FORCE_CPU or data.get("cpu_mode") or data.get("force_cpu") or data.get("cpu"):
                cmd.append("--cpu")
            if data.get("show_trails") or data.get("trails"):
                cmd.append("--show-trails")
            if data.get("show_ship_config") or data.get("show_config"):
                cmd.append("--show-ship-config")
            cmd.append(str(green_path))

            if red_path and red_path.exists():
                layout_opt = "KOTS_DUAL"
                cmd.extend(["--red-replay", str(red_path), "--kots-layout"])
            else:
                layout_opt = str(data.get("layout") or data.get("preset") or ("C" if ENABLE_INKPADS_LAYOUT else "A")).upper()
                if layout_opt in ("C", "INKPADS"):
                    cmd.extend(["--inkpads-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
                elif layout_opt in ("B", "WIDESCREEN"):
                    cmd.extend(["--discord-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
                elif layout_opt in ("D", "KOTS"):
                    cmd.extend(["--kots-layout"])
                else:
                    cmd.extend(["--discord-layout", "--stats-panel-width", "720"])

            # Explicit team name overrides if specified in payload or replays
            t0_name = data.get("team0_name") or data.get("team0Name")
            t1_name = data.get("team1_name") or data.get("team1Name")

            if not t0_name and len(replays) > 0 and isinstance(replays[0], dict):
                t0_name = (
                    replays[0].get("tag")
                    or replays[0].get("clan")
                    or replays[0].get("team")
                    or replays[0].get("team_name")
                    or replays[0].get("teamName")
                )

            if not t1_name and len(replays) > 1 and isinstance(replays[1], dict):
                t1_name = (
                    replays[1].get("tag")
                    or replays[1].get("clan")
                    or replays[1].get("team")
                    or replays[1].get("team_name")
                    or replays[1].get("teamName")
                )

            if t0_name:
                t0_name = translate_cn_team_tag(str(t0_name).strip())
                cmd.extend(["--team0-name", str(t0_name).strip()])
            if t1_name:
                t1_name = translate_cn_team_tag(str(t1_name).strip())
                cmd.extend(["--team1-name", str(t1_name).strip()])

            logger.info(f"[{session_id}] Executing renderer CLI command (layout: {layout_opt}, target: {target_size_mib} MiB)...")
            try:
                returncode, stdout, stderr = await _run_subprocess_with_timeout(
                    cmd, RENDERER_TIMEOUT_SEC, session_id, "Tournament renderer"
                )
            except TimeoutError:
                await _notify_failure(f"Renderer timed out after {RENDERER_TIMEOUT_SEC} seconds.")
                return

            if returncode != 0:
                err_text = stderr.decode('utf-8', errors='ignore')
                logger.error(f"[{session_id}] Tournament render failed with code {returncode}: {err_text}")
                if "ArenaIdMismatch" in err_text or "arena ID mismatch" in err_text:
                    fail_msg = "Replays are not from the same match (Arena ID mismatch)."
                elif "REPLAY_VERSION_NEWER" in err_text:
                    fail_msg = "Replay version is newer than supported by the renderer."
                elif "REPLAY_VERSION_OLDER" in err_text:
                    fail_msg = "Replay version is older than supported by the renderer."
                else:
                    fail_msg = f"Renderer exited with code {returncode}."
                await _notify_failure(fail_msg)
                return

            # Safety compression check if output exceeds guild limit
            output_path = await _recompress_video_if_needed(output_path, session_id, guild_limit_bytes)

            # Format embed details
            raw_ship = header.get("playerVehicle", "")
            raw_map = header.get("mapName", "") or header.get("mapDisplayName", "")
            raw_dt = header.get("dateTime", "")
            match_group = header.get("matchGroup", "")
            game_type = header.get("gameType", "")
            scenario = header.get("scenario", "")
            logic = header.get("logic", "") or header.get("gameLogic", "")

            is_dual = bool(red_path and red_path.exists())
            mode_name = get_game_mode_display_name(match_group, game_type, scenario, logic)
            if not mode_name:
                mode_name = "Tournament Domination" if "kots" in str(match_group).lower() or "tournament" in str(match_group).lower() else "Training Battle"

            ship_name = clean_ship_name(raw_ship)
            map_name = get_map_display_name(raw_map)
            formatted_dt = format_date_time(raw_dt)
            opponent_clan = get_opponent_clan(header, min_players=4)

            err_text = stderr.decode('utf-8', errors='ignore') if stderr else ""
            map_name = extract_map_name(err_text) or map_name
            ship_name = extract_ship_name(err_text) or ship_name
            outcome, winner_name, embed_color = resolve_match_outcome(header, err_text)
            team_alpha = extract_team_alpha(err_text)
            team_bravo = extract_team_bravo(err_text)
            f_clan, e_clan = get_team_clans(header, min_players=2, allow_underscore_prefix=True)

            if not e_clan and opponent_clan and opponent_clan != "N/A":
                e_clan = opponent_clan

            has_resolved_tags = bool(
                team_alpha and team_bravo
                and team_alpha not in ("[ALPHA]", "Alpha Team")
                and team_bravo not in ("[BRAVO]", "Bravo Team")
            )

            if has_resolved_tags:
                embed_title = f"{team_alpha} vs. {team_bravo}"
            elif f_clan and e_clan:
                f_tag = f"[{f_clan}]" if not f_clan.startswith("[") else f_clan
                e_tag = f"[{e_clan}]" if not e_clan.startswith("[") else e_clan
                embed_title = f"{f_tag} vs. {e_tag}"
            elif len(replays) >= 2 and isinstance(replays[0], dict) and isinstance(replays[1], dict) and (replays[0].get("tag") or replays[1].get("tag")):
                r0_tag = replays[0].get("tag") or ""
                r1_tag = replays[1].get("tag") or ""
                r0_trans = translate_cn_team_tag(r0_tag) or ""
                r1_trans = translate_cn_team_tag(r1_tag) or ""
                clean_r0 = f"[{r0_trans.strip('[]')}]" if r0_trans else (team_alpha or "[ALPHA]")
                clean_r1 = f"[{r1_trans.strip('[]')}]" if r1_trans else (team_bravo or "[BRAVO]")
                embed_title = f"{clean_r0} vs. {clean_r1}"
            elif is_dual:
                r0_tag = replays[0].get("tag") if len(replays) > 0 and isinstance(replays[0], dict) else ""
                r1_tag = replays[1].get("tag") if len(replays) > 1 and isinstance(replays[1], dict) else ""
                r0_trans = translate_cn_team_tag(r0_tag) or ""
                r1_trans = translate_cn_team_tag(r1_tag) or ""
                clean_r0 = f"[{r0_trans.strip('[]')}]" if r0_trans else ""
                clean_r1 = f"[{r1_trans.strip('[]')}]" if r1_trans else ""
                t1 = team_alpha if (team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team")) else (f"[{f_clan}]" if f_clan else (clean_r0 or "[ALPHA]"))
                t2 = team_bravo if (team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team")) else (f"[{e_clan}]" if e_clan else (clean_r1 or "[BRAVO]"))
                embed_title = f"{t1} vs. {t2}"
            else:
                embed_title = "Tournament Match"

            details = []
            if mode_name and map_name: details.append(f"**{mode_name}:** {map_name}")
            elif map_name: details.append(f"**Map:** {map_name}")

            if is_dual:
                if winner_name and winner_name != "Draw":
                    details.append(f"**Victory:** {winner_name}")
                elif winner_name == "Draw":
                    details.append("**Outcome:** Draw")
            else:
                if ship_name:
                    details.append(f"**Ship:** {ship_name}")

            if formatted_dt: details.append(f"**Date:** {formatted_dt}")
            info_line = " | ".join(details)

            embed = discord.Embed(
                title=embed_title,
                description=info_line,
                color=embed_color
            )

            file = discord.File(output_path, filename=f"tactical_match_{session_id}.mp4")
            posted_msg = await target_channel.send(embed=embed, file=file)
            logger.info(f"[{session_id}] Posted rendered match to target channel {target_channel_id}, message ID: {posted_msg.id}")

            try:
                await message.remove_reaction("⏳", bot.user)
            except Exception:
                pass
            try:
                await message.add_reaction("✅")
            except Exception:
                pass

            # Send callback back to wows-tournaments.com (if callback_url provided)
            if callback_url:
                cb_session, cb_owns = await _get_http_session()
                try:
                    cb_params = {
                        "messageId": str(posted_msg.id),
                        "channelId": str(target_channel_id),
                    }
                    if getattr(posted_msg, "guild", None):
                        cb_params["guildId"] = str(posted_msg.guild.id)

                    payload = {
                        "messageId": str(posted_msg.id),
                        "channelId": str(target_channel_id),
                        "guildId": str(posted_msg.guild.id) if getattr(posted_msg, "guild", None) else None,
                        "messageUrl": posted_msg.jump_url,
                        "jumpUrl": posted_msg.jump_url,
                        "winner": winner_name,
                        "teamAlpha": team_alpha,
                        "teamBravo": team_bravo,
                        "matchResult": outcome,
                    }
                    logger.info(f"[{session_id}] Sending callback to {callback_url} with params {cb_params} and payload {payload}")
                    try:
                        async with cb_session.post(callback_url, params=cb_params, json=payload, timeout=aiohttp.ClientTimeout(total=30), allow_redirects=False) as cb_resp:
                            cb_text = await cb_resp.text()
                            logger.info(f"[{session_id}] Callback HTTP response status: {cb_resp.status}, body: {cb_text}")

                            # If POST is not supported (405 Method Not Allowed), retry with GET
                            if cb_resp.status == 405:
                                logger.warning(f"[{session_id}] Callback POST returned 405 Method Not Allowed. Retrying with GET...")
                                async with cb_session.get(callback_url, params=cb_params, timeout=aiohttp.ClientTimeout(total=30), allow_redirects=False) as get_resp:
                                    get_text = await get_resp.text()
                                    logger.info(f"[{session_id}] GET Callback HTTP status: {get_resp.status}, body: {get_text}")
                    except Exception as cb_err:
                        logger.error(f"[{session_id}] Error sending tournament callback to {callback_url}: {cb_err}")
                finally:
                    if cb_owns:
                        await cb_session.close()

        finally:
            render_semaphore.release()

    except Exception as e:
        logger.exception(f"[{session_id}] Exception in tournament render pipeline: {e}")
        await _notify_failure(f"Internal error: {e}")
    finally:
        # Temp files cleanup
        compressed_cleanup = TEMP_DIR / f"{session_id}_compressed.mp4"
        for p in (green_path, red_path, output_path, roster_path, compressed_cleanup):
            if p and p.exists():
                try:
                    p.unlink()
                except Exception:
                    pass


def parse_version_string(version_str):
    """Parses a version string like '15, 5, 0, 12668706' into a dict."""
    if not version_str:
        return None
    parts = [p.strip() for p in version_str.split(",")]
    if len(parts) < 4:
        return None
    try:
        return {
            "major": int(parts[0]),
            "minor": int(parts[1]),
            "patch": int(parts[2]),
            "build": int(parts[3]),
            "version_tuple": (int(parts[0]), int(parts[1]), int(parts[2])),
            "version_str": f"{parts[0]}.{parts[1]}.{parts[2]}",
        }
    except ValueError:
        return None

def load_game_versions_toml():
    """Reads game_versions.toml line-by-line and maps build_number -> version_string."""
    mapping = {}
    toml_path = Path(__file__).parent.parent / "game_versions.toml"
    if not toml_path.exists():
        toml_path = Path(__file__).parent / "game_versions.toml"
    if toml_path.exists():
        try:
            content = toml_path.read_text(encoding="utf-8")
            current_build = None
            for line in content.splitlines():
                line = line.strip()
                if line.startswith("[versions."):
                    m = re.match(r'\[versions\.(\d+)\]', line)
                    if m:
                        current_build = int(m.group(1))
                elif line.startswith("version") and current_build is not None:
                    m = re.search(r'version\s*=\s*["\']([^"\']+)["\']', line)
                    if m:
                        mapping[current_build] = m.group(1)
                        current_build = None
        except Exception as e:
            logger.warning(f"Could not parse game_versions.toml: {e}")
    return mapping

def get_supported_versions():
    """Scans WOWS_EXTRACTED_DIR and WOWS_PATH/bin to list all supported versions and builds."""
    supported = []
    
    # 1. Scan WOWS_EXTRACTED_DIR
    extracted_dir = os.getenv('WOWS_EXTRACTED_DIR')
    if extracted_dir:
        extracted_path = Path(extracted_dir)
        if extracted_path.exists() and extracted_path.is_dir():
            for p in extracted_path.iterdir():
                if p.is_dir():
                    name = p.name
                    parts = name.split('_')
                    if len(parts) == 2:
                        v_str, b_str = parts
                        v_parts = v_str.split('.')
                        try:
                            v_tuple = tuple(int(x) for x in v_parts)
                            b_num = int(b_str)
                            supported.append({"version": v_tuple, "build": b_num})
                            continue
                        except ValueError:
                            pass
                    # Fallback: check metadata.toml
                    meta_path = p / "metadata.toml"
                    if meta_path.exists():
                        try:
                            version = None
                            build = None
                            with open(meta_path, "r", encoding="utf-8") as f:
                                for line in f:
                                    line = line.strip()
                                    if line.startswith("version"):
                                        m = re.search(r'version\s*=\s*["\']([^"\']+)["\']', line)
                                        if m: version = m.group(1)
                                    elif line.startswith("build"):
                                        m = re.search(r'build\s*=\s*(\d+)', line)
                                        if m: build = int(m.group(1))
                            if version and build:
                                v_parts = version.split('.')
                                v_tuple = tuple(int(x) for x in v_parts)
                                supported.append({"version": v_tuple, "build": build})
                        except Exception:
                            pass

    # 2. Scan WOWS_PATH/bin
    wows_path = os.getenv('WOWS_PATH', 'C:\\Games\\World_of_Warships')
    if wows_path:
        bin_path = Path(wows_path) / "bin"
        if bin_path.exists() and bin_path.is_dir():
            versions_map = load_game_versions_toml()
            for p in bin_path.iterdir():
                if p.is_dir() and p.name.isdigit():
                    build_num = int(p.name)
                    v_tuple = None
                    if build_num in versions_map:
                        v_str = versions_map[build_num]
                        try:
                            v_tuple = tuple(int(x) for x in v_str.split('.'))
                        except ValueError:
                            pass
                    supported.append({"version": v_tuple, "build": build_num})
                    
    return supported

def validate_replay_version(version_str):
    """Checks if a replay version is supported, older, or newer.
    Returns: (is_supported, error_message, is_newer)
    """
    parsed = parse_version_string(version_str)
    if not parsed:
        return True, None, False  # Let renderer attempt if we can't parse it
        
    supported = get_supported_versions()
    if not supported:
        return True, None, False  # No local version info to check against
        
    replay_build = parsed["build"]
    replay_ver = parsed["version_tuple"]
    
    # Exact match by build or version tuple
    if any(s["build"] == replay_build for s in supported):
        return True, None, False
        
    if replay_ver and any(s["version"] == replay_ver for s in supported if s["version"]):
        return True, None, False
        
    # Categorize mismatch
    valid_builds = [s["build"] for s in supported]
    valid_vers = [s["version"] for s in supported if s["version"]]
    
    is_newer = False
    is_older = False
    
    if valid_builds:
        if replay_build > max(valid_builds):
            is_newer = True
        elif replay_build < min(valid_builds):
            is_older = True
            
    if not is_newer and not is_older and valid_vers and replay_ver:
        if replay_ver > max(valid_vers):
            is_newer = True
        elif replay_ver < min(valid_vers):
            is_older = True
            
    ver_display = parsed["version_str"]
    if is_newer:
        msg = f"This replay is from a newer version of World of Warships (v{ver_display}) than what the renderer currently supports. The renderer is being updated to support this new build; please check back in a few days!"
        return False, msg, True
    elif is_older:
        msg = f"This replay is from an older version of World of Warships (v{ver_display}) which is no longer supported by the renderer."
        return False, msg, False
    else:
        msg = f"This replay version (v{ver_display}) is not supported by the renderer."
        return False, msg, False

def parse_replay_header(file_path):
    import struct
    try:
        with open(file_path, 'rb') as f:
            magic = f.read(4)
            if len(magic) < 4 or magic != b'\x12\x32\x34\x11':
                return {}
            
            block_count_bytes = f.read(4)
            if len(block_count_bytes) < 4:
                return {}
            
            header_size_bytes = f.read(4)
            if len(header_size_bytes) < 4:
                return {}
                
            header_size = struct.unpack('I', header_size_bytes)[0]
            if header_size == 0 or header_size > MAX_REPLAY_HEADER_BYTES:
                logger.warning(f"Ignoring replay header with invalid size: {header_size}")
                return {}

            header_json_bytes = f.read(header_size)
            if len(header_json_bytes) < header_size:
                return {}
                
            header_text = header_json_bytes.decode('utf-8', errors='ignore')
            return json.loads(header_text)
    except Exception as e:
        logger.warning(f"Error parsing replay header: {e}")
        return {}

def clean_ship_name(raw_name):
    if not raw_name:
        return ""
    # Strip prefix before hyphen or underscore
    if "-" in raw_name:
        parts = raw_name.split("-", 1)
        name = parts[1]
    elif "_" in raw_name:
        parts = raw_name.split("_", 1)
        name = parts[1]
    else:
        name = raw_name
    return name.replace("_", " ").replace("-", " ").title()

MAP_DISPLAY_NAMES = {
    "00_CO_ocean": "Ocean",
    "01_solomon_islands": "Solomon Islands",
    "03_big_race": "Big Race",
    "04_Archipelago": "Archipelago",
    "05_Ring": "Ring",
    "08_Neighbors": "Neighbors",
    "08_NE_passage": "Strait",
    "10_NE_big_race": "Big Race",
    "13_Border_Empire": "Empire's Border",
    "13_OC_new_dawn": "New Dawn",
    "14_Atlantic": "The Atlantic",
    "15_NE_north": "North",
    "16_OC_bees_to_honey": "Hotspot",
    "17_NA_fault_line": "Fault Line",
    "18_NE_ice_islands": "Islands of Ice",
    "19_OC_prey": "Trap",
    "20_NE_two_brothers": "Two Brothers",
    "22_tierra_del_fuego": "Land of Fire",
    "23_shards": "Shards",
    "23_Shards": "Shards",
    "25_sea_hope": "Sea of Fortune",
    "28_naval_mission": "Tears of the Desert",
    "33_GH_gold_harbor": "Riprap",
    "33_new_tierra": "Polar",
    "34_OC_guam": "Guam",
    "34_OC_islands": "Islands",
    "35_NE_north_winter": "Northern Lights",
    "37_FC_mountain_range": "Mountain Range",
    "37_Ridge": "Mountain Range",
    "38_Canada": "Shatter",
    "38_J_warrior": "Warrior's Path",
    "40_Okinawa": "Okinawa",
    "41_Conquest": "Trident",
    "42_Neighbors": "Neighbors",
    "44_Path_warrior": "Warrior's Path",
    "45_Zigzag": "Loop",
    "46_Estuary": "Estuary",
    "47_Sleeping_Giant": "Sleeping Giant",
    "50_Gold_harbor": "Haven",
    "51_Greece": "Greece",
    "52_Britain": "Crash Zone Alpha",
    "52_crashed_harbor": "Crash Zone Alpha",
    "53_Shoreside": "Northern Waters",
    "53_waterline": "Waterline",
    "54_Faroe": "The Faroe Islands",
    "55_Seychelles": "Seychelles",
    "56_AngleWings": "Sunset Isle",
    "56_AngelWings": "Angel's Wings",
    "57_RioDeJaneiro": "Raider's Bay",
    "RioDeJaneiro": "Raider's Bay",
    "Canada": "Shatter",
    "Conquest": "Trident",
    "r01_military_navigation": "Riposte",
    "s06_Atoll": "Narai",
}

def get_map_display_name(raw_map):
    if not raw_map:
        return ""

    key = raw_map
    if key.startswith("spaces/"):
        key = key[7:]

    if key in MAP_DISPLAY_NAMES:
        return MAP_DISPLAY_NAMES[key]

    # Fallback: clean up internal directory name
    parts = key.split("_")
    cleaned_parts = [p.capitalize() for p in parts if not p.isdigit()]
    return " ".join(cleaned_parts)

def format_date_time(raw_dt):
    if not raw_dt:
        return ""
    from datetime import datetime
    try:
        dt = datetime.strptime(raw_dt, "%d.%m.%Y %H:%M:%S")
        month = str(dt.month)
        day = str(dt.day)
        year = str(dt.year)[-2:]
        time_str = dt.strftime("%I:%M %p").lstrip("0")
        return f"{month}/{day}/{year} {time_str}"
    except Exception:
        return raw_dt

CN_TEAM_TAGS = {
    "唐宋元明清": "TSYMQ",
    "TSYMQ": "TSYMQ",
    "团子大家族": "CL",
    "CL": "CL",
    "御兽宗": "YuShr",
    "YUSHR": "YuShr",
    "YuShr": "YuShr",
    "TIVAT": "TIVAT",
    "MAJO": "MAJO",
    "QTDD": "QTDD",
    "HFC": "HFC",
    "鸽子窝": "GZW",
    "GZW": "GZW",
}

def translate_cn_team_tag(raw: Optional[str]) -> Optional[str]:
    if not raw:
        return raw
    s = str(raw).strip().strip("[]【】()（）").strip()
    s_upper = s.upper()
    if s in CN_TEAM_TAGS:
        return CN_TEAM_TAGS[s]
    if s_upper in CN_TEAM_TAGS:
        return CN_TEAM_TAGS[s_upper]
    for cn_name, tag in CN_TEAM_TAGS.items():
        if not cn_name.isascii() and cn_name in s:
            return tag
    return s

def _extract_raw_marker(stderr_text: str, marker: str) -> str:
    if not stderr_text:
        return ""
    m = re.search(rf'{re.escape(marker)}:\s*([^\r\n]+)', stderr_text)
    if not m:
        return ""
    return re.sub(r'\x1b\[[0-9;]*[a-zA-Z]', '', m.group(1)).strip()

def _extract_team_marker(stderr_text: str, marker: str) -> str:
    cleaned = _extract_raw_marker(stderr_text, marker)
    if not cleaned:
        return ""
    if cleaned.startswith("[") and cleaned.endswith("]"):
        return f"[{translate_cn_team_tag(cleaned[1:-1])}]"
    return translate_cn_team_tag(cleaned)

def extract_winning_team(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "WINNING_TEAM")

def extract_team_alpha(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "TEAM_ALPHA")

def extract_team_bravo(stderr_text: str) -> str:
    return _extract_team_marker(stderr_text, "TEAM_BRAVO")

def extract_self_player(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "SELF_PLAYER")

def extract_map_name(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "MAP_NAME")

def extract_ship_name(stderr_text: str) -> str:
    return _extract_raw_marker(stderr_text, "SHIP_NAME")

def extract_match_result(stderr_text: str) -> str:
    cleaned = _extract_raw_marker(stderr_text, "MATCH_RESULT")
    if not cleaned:
        return ""
    m = re.match(r'([A-Za-z0-9 ]+)', cleaned)
    return m.group(1).strip() if m else ""

def get_originating_player_display(header: Any, stderr_text: str = "") -> str:
    """Return '[CLAN] Username' (or 'Username') for the replay's originating player."""
    from_renderer = extract_self_player(stderr_text)
    if from_renderer:
        return from_renderer

    if not isinstance(header, dict):
        return ""
    player_name = str(header.get("playerName") or "").strip()
    player_clan = ""

    vehicles = header.get("vehicles", [])
    if isinstance(vehicles, list):
        for v in vehicles:
            if not isinstance(v, dict) or v.get("relation") != 0:
                continue
            raw_clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan") or ""
            player_clan = str(raw_clan).strip().strip("[]")
            if not player_name:
                player_name = str(v.get("name") or "").strip()
            break

    if not player_name:
        return ""
    if player_clan and not player_name.startswith(f"[{player_clan}]"):
        return f"[{player_clan}] {player_name}"
    return player_name

def resolve_match_outcome(header, stderr_text: str):
    """
    Determines friendly match outcome (Victory, Defeat, Draw), objective winning team, and embed color.
    Returns (outcome, winner_name, embed_color).
    """
    err_text = stderr_text or ""
    winner_name = extract_winning_team(err_text)
    match_result = extract_match_result(err_text)
    team_alpha = extract_team_alpha(err_text)
    team_bravo = extract_team_bravo(err_text)
    f_clan, e_clan = get_team_clans(header)

    # If winner_name is generic "Alpha Team" or "Bravo Team", substitute the resolved team tag
    if winner_name == "Alpha Team":
        winner_name = team_alpha or (f"[{f_clan}]" if f_clan else "[ALPHA]")
    elif winner_name == "Bravo Team":
        winner_name = team_bravo or (f"[{e_clan}]" if e_clan else "[BRAVO]")

    # 1. Use MATCH_RESULT from renderer (perspective-aware) if present
    if match_result:
        outcome = match_result
    elif winner_name:
        # 2. Fallback: inspect self player's teamId (relation == 0) from header
        self_team = None
        if isinstance(header, dict):
            vehicles = header.get("vehicles", [])
            if isinstance(vehicles, list):
                for v in vehicles:
                    if isinstance(v, dict) and v.get("relation") == 0:
                        self_team = v.get("teamId")
                        break
        alpha_aliases = ("Alpha Team", team_alpha, f"[{f_clan}]" if f_clan else "[ALPHA]")
        if self_team is not None and winner_name in (*alpha_aliases, "Bravo Team", team_bravo, f"[{e_clan}]" if e_clan else "[BRAVO]"):
            winning_team_id = 0 if winner_name in alpha_aliases else 1
            outcome = "Victory" if winning_team_id == self_team else "Defeat"
        elif winner_name == "Draw":
            outcome = "Draw"
        else:
            outcome = "Victory" if winner_name in alpha_aliases else "Defeat"
    else:
        outcome = ""

    if outcome == "Victory":
        embed_color = 0x2ECC71  # Green
    elif outcome == "Defeat":
        embed_color = 0xE74C3C  # Red
    elif outcome == "Draw":
        embed_color = 0xF1C40F  # Gold
    else:
        embed_color = 0x95A5A6  # Neutral slate when outcome is unknown/incomplete

    return outcome, winner_name, embed_color

_MATCH_GROUP_TITLES = {
    "pvp": "Random Battle",
    "ranked": "Ranked Battle",
    "clan": "Clan Battle",
    "cvc": "Clan Battle",
    "cw": "Clan Battle",
    "cooperative": "Co-op Battle",
    "coop": "Co-op Battle",
    "brawl": "Brawl",
    "pve": "Operation",
    "training": "Training Battle",
    "trainingroom": "Training Battle",
    "training_room": "Training Battle",
    "custom": "Training Battle",
    "event": "Event Mode",
}

_GAME_TYPE_TITLES = {
    "randombattle": "Random Battle",
    "standartbattle": "Random Battle",
    "rankedbattle": "Ranked Battle",
    "oldrankedbattle": "Ranked Battle",
    "clanbattle": "Clan Battle",
    "clubbattle": "Clan Battle",
    "cooperativebattle": "Co-op Battle",
    "brawlbattle": "Brawl",
    "pvebattle": "Operation",
    "trainingbattle": "Training Battle",
    "eventbattle": "Event Mode",
}

def _resolve_base_battle_type(match_group, game_type, scenario=""):
    group = str(match_group).strip().lower() if match_group else ""
    gtype = str(game_type).strip().lower() if game_type else ""
    scen = str(scenario).strip().lower() if scenario else ""
    combined = f"{group} {gtype} {scen}"

    if "tournament" in combined or "four areas" in combined or "four_areas" in combined or "kots" in combined:
        return "Tournament Battle"
    if "asymmetric" in combined:
        return "Asymmetric Battle"
    if group in _MATCH_GROUP_TITLES:
        return _MATCH_GROUP_TITLES[group]
    if "operation" in gtype or "scenario" in gtype:
        return "Operation"
    if gtype in _GAME_TYPE_TITLES:
        return _GAME_TYPE_TITLES[gtype]
    if match_group:
        return str(match_group).strip().title()
    if game_type:
        return str(game_type).strip().title()
    return ""

def get_battle_type_title(match_group, game_type, scenario=""):
    return _resolve_base_battle_type(match_group, game_type, scenario) or "Battle"

def classify_match_context(header) -> tuple[bool, bool, bool]:
    """Return (is_clan_battle, is_tournament, is_training) from replay header metadata."""
    if not isinstance(header, dict):
        return False, False, False
    match_group = str(header.get("matchGroup", "")).strip().lower()
    game_type = str(header.get("gameType", "")).strip().lower()
    scenario = str(header.get("scenario", "")).strip().lower()
    combined = f"{match_group} {game_type} {scenario}"

    is_clan_battle = any(x in match_group or x in game_type for x in ("clan", "cvc", "cw"))
    is_tournament = (
        "tournament" in combined
        or "four areas" in scenario
        or "four_areas" in scenario
        or "kots" in combined
    )
    is_training = (
        match_group in ("training", "trainingroom", "training_room", "custom")
        or "training" in game_type
    )
    return is_clan_battle, is_tournament, is_training

def get_team_clans(header, min_players=4, allow_underscore_prefix=False):
    """
    Extracts majority clan tag for Team 0 (friendly) and Team 1 (enemy).
    Returns (friendly_clan, enemy_clan), requiring at least min_players per team.
    """
    if not isinstance(header, dict):
        return "", ""
    vehicles = header.get("vehicles", [])
    if not vehicles or not isinstance(vehicles, list):
        return "", ""

    team_clans = {0: Counter(), 1: Counter()}

    for v in vehicles:
        if not isinstance(v, dict):
            continue
        relation = v.get("relation")
        # Ignore spectators (relation == 3, isSpectator, shipId == 0, etc.)
        if relation == 3 or v.get("isSpectator") or v.get("shipId") == 0:
            continue
        clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan")
        name = v.get("name", "")
        if not clan and name.startswith("[") and "]" in name:
            clan = name[1:name.index("]")]
        if not clan and allow_underscore_prefix and "_" in name:
            parts = name.split("_")
            if len(parts) >= 2 and parts[0]:
                clan = parts[0]
        if not clan:
            continue
        clan = str(clan).strip()
        if not clan:
            continue

        team_id = 0 if relation in (0, 1) else 1
        team_clans[team_id][clan] += 1

    f_clan = ""
    if team_clans[0]:
        tag, count = team_clans[0].most_common(1)[0]
        if count >= min_players:
            f_clan = tag

    e_clan = ""
    if team_clans[1]:
        tag, count = team_clans[1].most_common(1)[0]
        if count >= min_players:
            e_clan = tag

    return f_clan, e_clan

def _format_bracket_tag(tag: str) -> str:
    return tag if tag.startswith("[") else f"[{tag}]"

def resolve_render_embed_data(
    header: Dict[str, Any],
    stderr_text: str,
    *,
    is_dual: bool = False,
    mode_name: str = "",
    map_name: str = "",
    ship_name: str = "",
    formatted_dt: str = "",
    opponent_clan: str = "",
    analyzer_f_clan: Optional[str] = None,
    analyzer_e_clan: Optional[str] = None,
    analyzer_result: Optional[str] = None,
) -> Dict[str, Any]:
    """Compute embed title, description line, color, outcome, winner, and clan tags."""
    match_group = header.get("matchGroup", "") if isinstance(header, dict) else ""
    game_type = header.get("gameType", "") if isinstance(header, dict) else ""
    scenario = header.get("scenario", "") if isinstance(header, dict) else ""
    is_clan_battle, is_tournament, is_training = classify_match_context(header)
    is_competitive = is_dual or is_clan_battle or is_tournament or is_training

    outcome, winner_name, embed_color = resolve_match_outcome(header, stderr_text)
    if not outcome and analyzer_result:
        res_upper = str(analyzer_result).strip().upper()
        if res_upper == "VICTORY":
            outcome, embed_color = "Victory", 0x2ECC71
        elif res_upper == "DEFEAT":
            outcome, embed_color = "Defeat", 0xE74C3C
        elif res_upper == "DRAW":
            outcome, embed_color = "Draw", 0xF1C40F

    f_clan, e_clan = "", ""
    team_alpha, team_bravo = "", ""
    has_resolved_tags = False

    if is_competitive:
        team_alpha = extract_team_alpha(stderr_text)
        team_bravo = extract_team_bravo(stderr_text)
        min_p = 2 if (is_tournament or is_clan_battle or is_dual) else 4
        f_clan, e_clan = get_team_clans(
            header,
            min_players=min_p,
            allow_underscore_prefix=(is_tournament or is_dual),
        )
        if not f_clan and analyzer_f_clan:
            f_clan = analyzer_f_clan
        elif not f_clan and team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team"):
            f_clan = team_alpha.strip("[]")
        if not e_clan and analyzer_e_clan:
            e_clan = analyzer_e_clan
        elif not e_clan and opponent_clan and opponent_clan != "N/A":
            e_clan = opponent_clan
        elif not e_clan and team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team"):
            e_clan = team_bravo.strip("[]")

        has_resolved_tags = bool(
            team_alpha and team_bravo
            and team_alpha not in ("[ALPHA]", "Alpha Team")
            and team_bravo not in ("[BRAVO]", "Bravo Team")
        )

    if not winner_name and is_clan_battle:
        if outcome == "Victory" and f_clan:
            winner_name = _format_bracket_tag(f_clan.strip("[]"))
        elif outcome == "Defeat" and e_clan:
            winner_name = _format_bracket_tag(e_clan.strip("[]"))
        elif outcome == "Draw":
            winner_name = "Draw"

    is_scrim = is_competitive and bool(f_clan and e_clan and f_clan.upper() == e_clan.upper())
    show_vs_title = is_clan_battle or is_tournament or is_scrim or (is_training and bool(f_clan and e_clan))
    battle_type_title = get_battle_type_title(match_group, game_type, scenario)
    player_display = get_originating_player_display(header, stderr_text)
    resolved_map = extract_map_name(stderr_text) or map_name
    resolved_ship = extract_ship_name(stderr_text) or ship_name

    if is_competitive and has_resolved_tags:
        embed_title = f"{team_alpha} vs. {team_bravo}"
    elif is_dual:
        t1 = team_alpha if (team_alpha and team_alpha not in ("[ALPHA]", "Alpha Team")) else (_format_bracket_tag(f_clan) if f_clan else "[ALPHA]")
        t2 = team_bravo if (team_bravo and team_bravo not in ("[BRAVO]", "Bravo Team")) else (_format_bracket_tag(e_clan) if e_clan else "[BRAVO]")
        embed_title = f"{t1} vs. {t2}"
    elif show_vs_title:
        prefix = "[Tournament] " if is_tournament else ("[Scrim] " if is_scrim else "")
        if f_clan and e_clan:
            embed_title = f"{prefix}{_format_bracket_tag(f_clan)} vs. {_format_bracket_tag(e_clan)}"
        elif e_clan:
            embed_title = f"{prefix}vs. {_format_bracket_tag(e_clan)}"
        elif is_tournament:
            embed_title = "Tournament Match"
        elif player_display:
            embed_title = f"Clan Battle: {player_display}"
        else:
            embed_title = "Clan Battle"
    else:
        embed_title = f"{battle_type_title}: {player_display}" if player_display else f"{battle_type_title} Render Complete"

    details = []
    if is_dual or is_clan_battle or show_vs_title:
        if mode_name and resolved_map and mode_name.lower() != battle_type_title.lower():
            details.append(f"**{mode_name}:** {resolved_map}")
        elif resolved_map:
            details.append(f"**Map:** {resolved_map}")
        if winner_name and winner_name != "Draw":
            details.append(f"**Victory:** {winner_name}")
        elif winner_name == "Draw":
            details.append("**Outcome:** Draw")
    else:
        if mode_name and resolved_map and mode_name.lower() != battle_type_title.lower():
            details.append(f"**{mode_name}:** {resolved_map}")
        elif resolved_map:
            details.append(f"**Map:** {resolved_map}")

    if not is_dual and not is_clan_battle and resolved_ship:
        details.append(f"**Ship:** {resolved_ship}")
    if formatted_dt:
        details.append(f"**Date:** {formatted_dt}")

    return {
        "embed_title": embed_title,
        "info_line": " | ".join(details),
        "embed_color": embed_color,
        "outcome": outcome,
        "winner_name": winner_name,
        "f_clan": f_clan,
        "e_clan": e_clan,
    }

def get_game_mode_display_name(match_group, game_type, scenario="", logic=""):
    group = str(match_group).strip().lower() if match_group else ""
    gtype = str(game_type).strip().lower() if game_type else ""
    scen = str(scenario).strip().lower() if scenario else ""
    log = str(logic).strip().lower() if logic else ""

    combined = f"{gtype} {scen} {log}"

    # Specific match mode / rule set detection from replay metadata
    if "tournament" in combined or "four areas" in combined or "four_areas" in combined or "kots" in combined:
        return "Tournament Domination"
    elif "clandomination" in combined or "clan_domination" in combined or "clan domination" in combined or "cvc_domination" in combined or (group in ("clan", "cvc", "cw") and "domination" in combined):
        return "Clan Domination"
    elif "domination" in combined:
        return "Domination"
    elif "armsrace" in combined or "arms_race" in combined or "arms race" in combined:
        return "Arms Race"
    elif "epicenter" in combined:
        return "Epicenter"
    elif "airship" in combined or "escort" in combined:
        return "Airship Escort"
    elif "convoy" in combined:
        return "Convoy"
    elif "asymmetric" in combined:
        return "Asymmetric Battle"
    elif "standard" in combined:
        return "Standard Battle"

    return _resolve_base_battle_type(match_group, game_type, scenario)

def get_opponent_clan(header, min_players=4):
    """Extracts opponent clan tag from replay header vehicles list."""
    if not isinstance(header, dict):
        return ""
    vehicles = header.get("vehicles", [])
    if not vehicles or not isinstance(vehicles, list):
        return ""
    
    # 1. First try by relation == 2 (Enemy team)
    enemy_clan_counts = {}
    all_team_clans = {} # team_id -> Counter(clanTag)
    
    for v in vehicles:
        if not isinstance(v, dict):
            continue
        relation = v.get("relation")
        
        clan = v.get("clanTag") or v.get("clanAbbrev") or v.get("clan_tag") or v.get("clan")
        name = v.get("name", "")
        if not clan:
            if name.startswith("[") and "]" in name:
                clan = name[1:name.index("]")]
        
        if not clan:
            continue
            
        clan = str(clan).strip()
        if not clan:
            continue
            
        if relation == 2:
            enemy_clan_counts[clan] = enemy_clan_counts.get(clan, 0) + 1
            
        team_id = 0 if relation in (0, 1) else 1
        if team_id not in all_team_clans:
            all_team_clans[team_id] = {}
        all_team_clans[team_id][clan] = all_team_clans[team_id].get(clan, 0) + 1
    
    if enemy_clan_counts:
        sorted_clans = sorted(enemy_clan_counts.items(), key=lambda x: x[1], reverse=True)
        top_clan, count = sorted_clans[0]
        if count >= min_players:
            return top_clan
        # If min_players condition fails, still return top enemy clan if at least 1 exists
        return top_clan

    # 2. Fallback: Check enemy team (team_id 1 when player is team 0)
    enemy_team = 1
    if enemy_team in all_team_clans and all_team_clans[enemy_team]:
        sorted_clans = sorted(all_team_clans[enemy_team].items(), key=lambda x: x[1], reverse=True)
        return sorted_clans[0][0]
        
    return ""





def build_telemetry_dict(
    header: dict,
    analyzer_inst: Any,
    outcome: str,
    winner_name: Optional[str],
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    session_id: str
) -> Optional[dict]:
    """
    Constructs match telemetry adhering strictly to telemetry.schema.json (v1.0.0).
    Reuses metadata already parsed by ReplayAnalyzer (line 1133) with zero extra CPU overhead.
    """
    meta = analyzer_inst.get_metadata() if analyzer_inst else {}

    # 1. Resolve Arena ID (must be non-empty numeric string matching ^[0-9]+$)
    raw_arena_id = meta.get("arena_id") or header.get("arenaUniqueID") or ""
    arena_id = str(raw_arena_id).strip()
    if not arena_id.isdigit():
        logger.debug(f"[{session_id}] Telemetry skipped: arena_id '{arena_id}' is non-numeric or missing.")
        return None

    # 2. Match Date & Fingerprint ({date}_{arena_id})
    date_time = meta.get("match_date") or header.get("dateTime") or ""
    match_fingerprint = ""
    if date_time:
        from datetime import datetime
        try:
            dt = datetime.strptime(date_time, "%d.%m.%Y %H:%M:%S")
            match_fingerprint = f"{dt.strftime('%Y-%m-%d_%H-%M-%S')}_{arena_id}"
        except Exception:
            clean_dt = re.sub(r'[^0-9]', '_', date_time).strip('_')
            match_fingerprint = f"{clean_dt}_{arena_id}"
    if not match_fingerprint:
        match_fingerprint = f"match_{arena_id}"

    # 3. Outcome Normalization ("VICTORY", "DEFEAT", "DRAW", "UNKNOWN")
    norm_outcome = str(outcome).upper().strip() if outcome else ""
    if norm_outcome not in ("VICTORY", "DEFEAT", "DRAW"):
        meta_res = str(meta.get("result", "")).upper().strip()
        if meta_res in ("VICTORY", "DEFEAT", "DRAW"):
            norm_outcome = meta_res
        else:
            norm_outcome = "UNKNOWN"

    # 4. Winner Team
    resolved_winner = winner_name
    if not resolved_winner:
        if norm_outcome == "VICTORY":
            resolved_winner = friendly_clan or "Friendly Team"
        elif norm_outcome == "DEFEAT":
            resolved_winner = enemy_clan or "Enemy Team"
        else:
            resolved_winner = None

    # 5. Clans
    f_clan = friendly_clan or meta.get("friendly_clan") or "Unknown"
    e_clan = enemy_clan or meta.get("enemy_clan") or "Unknown"

    # 6. Duration
    try:
        game_dur = float(meta.get("game_duration") or header.get("duration") or 1200.0)
    except (ValueError, TypeError):
        game_dur = 1200.0

    # 7. Events Count & Team Scores
    events_count = len(analyzer_inst.events) if (analyzer_inst and hasattr(analyzer_inst, "events")) else 0
    scores = [0, 0]
    if analyzer_inst and hasattr(analyzer_inst, "team_scores") and len(analyzer_inst.team_scores) >= 2:
        try:
            scores = [int(analyzer_inst.team_scores[0]), int(analyzer_inst.team_scores[1])]
        except (ValueError, TypeError):
            scores = [0, 0]

    # 8. Player Stats (strictly compliant with telemetry.schema.json)
    raw_stats = meta.get("player_stats") or []
    sanitized_player_stats = []
    valid_classes = {"DD", "CA", "CL", "BB", "CV", "SS", "Unknown"}

    for p in raw_stats:
        if not isinstance(p, dict):
            continue
        s_class = str(p.get("ship_class", "CA")).strip()
        if s_class not in valid_classes:
            s_class = "Unknown"

        sanitized_player_stats.append({
            "account_id": p.get("account_id"),
            "name": str(p.get("name") or "Unknown"),
            "clan": str(p.get("clan") or ""),
            "team": 0 if p.get("team") == 0 else 1,
            "ship_id": p.get("ship_id"),
            "ship_name": str(p.get("ship_name") or "Unknown"),
            "ship_index": str(p.get("ship_index") or ""),
            "ship_class": s_class,
            "has_radar": bool(p.get("has_radar", False)),
            "has_hydro": bool(p.get("has_hydro", False)),
            "damage": float(p.get("damage") or 0),
            "received": float(p.get("received") or 0),
            "spotting": float(p.get("spotting") or 0),
            "potential": float(p.get("potential") or 0),
            "wpa": float(p.get("wpa") or 0.0),
            "uwpa": float(p.get("uwpa") or 0.0),
            "survived": bool(p.get("survived", False)),
        })

    return {
        "schema_version": "1.0.0",
        "producer": "inkpads-minimap-renderer-bot",
        "arena_id": arena_id,
        "match_fingerprint": match_fingerprint,
        "outcome": norm_outcome,
        "winner_team": resolved_winner,
        "friendly_clan": f_clan,
        "enemy_clan": e_clan,
        "map_name": map_name or "Unknown Map",
        "date_time": date_time,
        "game_duration": game_dur,
        "events_count": events_count,
        "team_scores": scores,
        "player_stats": sanitized_player_stats,
    }


async def dispatch_smart_telemetry(
    client: discord.Client,
    webhook_url: str,
    replay_bytes: bytes,
    replay_filename: str,
    header: dict,
    analyzer_inst: Any,
    outcome: str,
    winner_name: Optional[str],
    friendly_clan: str,
    enemy_clan: str,
    map_name: str,
    session_id: str,
    timeout_sec: float = 5.0
):
    """
    Shadow-dispatches match telemetry and raw replay binary to private Discord buffer.
    Immune to race conditions with replay_path.unlink() via in-memory replay_bytes.
    Bounded by hard timeout circuit breaker (default 5.0s).
    """
    if not ENABLE_SMART_PRODUCER or not webhook_url:
        return

    try:
        telemetry_dict = build_telemetry_dict(
            header=header,
            analyzer_inst=analyzer_inst,
            outcome=outcome,
            winner_name=winner_name,
            friendly_clan=friendly_clan,
            enemy_clan=enemy_clan,
            map_name=map_name,
            session_id=session_id
        )
        if not telemetry_dict:
            return

        # Build Discord Embed per SPEC-01 Section 4
        f_clan = telemetry_dict["friendly_clan"]
        e_clan = telemetry_dict["enemy_clan"]
        outcome_val = telemetry_dict["outcome"]
        arena_id_val = telemetry_dict["arena_id"]
        date_time_val = telemetry_dict["date_time"]
        duration_sec = telemetry_dict["game_duration"]
        minutes = int(duration_sec // 60)
        seconds = int(duration_sec % 60)

        if outcome_val == "VICTORY":
            embed_color = 0x2ECC71  # Green
        elif outcome_val == "DEFEAT":
            embed_color = 0xE74C3C  # Red
        else:
            embed_color = 0xF1C40F  # Amber

        embed = discord.Embed(
            title=f"CB Telemetry: [{f_clan}] vs [{e_clan}]",
            description=f"**Result:** {outcome_val} | **Map:** {telemetry_dict['map_name']}",
            color=embed_color
        )
        embed.add_field(name="Arena ID", value=f"`{arena_id_val}`", inline=True)
        embed.add_field(name="Date", value=f"`{date_time_val}`", inline=True)
        embed.add_field(name="Duration", value=f"`{minutes}m {seconds:02d}s`", inline=True)
        embed.set_footer(text="InkPads Smart Producer v1.0.0 • Pre-Chewed Ingest")

        # Build multipart attachments
        import io
        replay_file = discord.File(io.BytesIO(replay_bytes), filename=replay_filename)
        json_bytes = json.dumps(telemetry_dict, indent=2, ensure_ascii=False).encode('utf-8')
        telemetry_file = discord.File(io.BytesIO(json_bytes), filename="telemetry.json")

        async def _do_send():
            session = getattr(client, "_http_session", None)
            if session and not session.closed:
                wh = discord.Webhook.from_url(webhook_url, session=session)
                await wh.send(embed=embed, files=[replay_file, telemetry_file])
            else:
                async with aiohttp.ClientSession() as fallback_session:
                    wh = discord.Webhook.from_url(webhook_url, session=fallback_session)
                    await wh.send(embed=embed, files=[replay_file, telemetry_file])

        # Enforce timeout circuit breaker (Python 3.10 and 3.11+ compatible)
        if hasattr(asyncio, "timeout"):
            async with asyncio.timeout(timeout_sec):
                await _do_send()
        else:
            await asyncio.wait_for(_do_send(), timeout=timeout_sec)

        logger.info(f"[{session_id}] Smart Producer telemetry dispatched successfully for arena {arena_id_val}.")

    except asyncio.TimeoutError:
        logger.warning(f"[{session_id}] Smart Producer dispatch timed out after {timeout_sec}s. Dropped safely.")
    except Exception as exc:
        logger.debug(f"[{session_id}] Smart Producer dispatch failed safely: {exc}")



async def _render_impl(
    interaction: discord.Interaction, 
    replay: discord.Attachment,
    red_replay: discord.Attachment = None,
    show_trails: bool = False,
    show_config: bool = False,
    cpu_mode: bool = False,
    layout_preset: app_commands.Choice[str] = None,
):
    # Acknowledge and defer immediately (Discord requires responses within 3 seconds)
    try:
        await interaction.response.defer(ephemeral=False)
    except (discord.NotFound, discord.HTTPException) as e:
        if getattr(e, 'code', 0) == 10062 or "10062" in str(e):
            logger.error("Failed to defer interaction: Unknown Interaction (Error 10062). "
                         "This is usually caused by latency, slow file upload, or your Windows system clock running out of sync with Discord's servers. "
                         "Please ensure your system time is synchronized (Settings > Time & Language > Date & time > Sync now).")
        raise e

    if not replay.filename.lower().endswith('.wowsreplay'):
        await interaction.followup.send("The provided file is not a valid .wowsreplay format.", ephemeral=True)
        return
    if red_replay and not red_replay.filename.lower().endswith('.wowsreplay'):
        await interaction.followup.send("The provided secondary file is not a valid .wowsreplay format.", ephemeral=True)
        return
    
    # Create unique session ID
    session_id = str(uuid.uuid4())[:8]
    replay_path = TEMP_DIR / f"{session_id}_green.wowsreplay"
    red_replay_path = TEMP_DIR / f"{session_id}_red.wowsreplay" if red_replay else None
    output_path = TEMP_DIR / f"{session_id}.mp4"

    logger.info(f"[{session_id}] Initiating render pipeline. Primary: {replay.filename}")
    
    # Send initial status embed
    embed = discord.Embed(
        title="Processing Replay",
        description=f"File: {replay.filename}\nStatus: Initializing render engine...",
        color=0x808080 # Grey
    )
    # Handle Queue Status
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
        # Block until we acquire a render slot
        await render_semaphore.acquire()
        semaphore_acquired = True
        if session_id in render_queue:
            render_queue.remove(session_id)

        # Update embed now that we are executing
        embed.description = f"File: `{replay.filename}`\nStatus: Initializing render engine..."
        await interaction.edit_original_response(embed=embed)

        # 1. Download
        await replay.save(replay_path)
        if red_replay:
            await red_replay.save(red_replay_path)

        # Parse header & validate version off the event loop
        header = await asyncio.to_thread(parse_replay_header, replay_path)

        # Early Version Validation
        version_str = header.get("clientVersionFromExe", "")
        is_supported, err_msg, is_newer = await asyncio.to_thread(validate_replay_version, version_str)
        if not is_supported:
            logger.warning(f"[{session_id}] Replay version unsupported: {version_str} - {err_msg}")
            embed.title = "Unsupported Version"
            embed.color = 0xE67E22 # Orange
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

        # Update state to Rendering
        embed.title = "Rendering Minimap"
        embed.color = 0x3498DB # Blue

        details = []
        if mode_name and map_name:
            details.append(f"**{mode_name}:** {map_name}")
        elif map_name:
            details.append(f"**Map:** {map_name}")
        if not is_dual and ship_name:
            details.append(f"**Ship:** {ship_name}")
        if formatted_dt: details.append(f"**Date:** {formatted_dt}")
        if opponent_clan: details.append(f"**Opponent:** [{opponent_clan}]")
        info_line = " | ".join(details)
        
        embed.description = f"{info_line}\n\nStatus: [░░░░░░░░░░] 0%\nRendering..."
        await interaction.edit_original_response(embed=embed)

        # 3. Build CLI Command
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
        if show_trails: cmd.append("--show-trails")
        if show_config: cmd.append("--show-ship-config")
        if cpu_mode or FORCE_CPU: cmd.append("--cpu")

        preset_val = layout_preset.value if layout_preset else ("D" if red_replay else "A")
        if preset_val == "D":
            cmd.append("--kots-layout")
        elif preset_val == "A":
            # Option A: Standard Default (16:10 side stats panel layout)
            cmd.extend(["--discord-layout", "--stats-panel-width", "720"])
        elif preset_val == "B":
            # Option B: Widescreen (16:9 side stats panel layout)
            cmd.extend(["--discord-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])
        elif preset_val == "C":
            # Option C: InkPads (16:9 Clan Battles high-density layout)
            cmd.extend(["--inkpads-layout", "--aspect-ratio-16-9", "--stats-panel-width", "928"])

        # 4. Render
        process = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)

        async def update_progress():
            try:
                for i in range(1, 10):
                    await asyncio.sleep(12) # Roughly 120s total render time, updated less frequently
                    bar = '█' * i + '░' * (10 - i)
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
            # 5. Compress if needed
            output_path = await _recompress_video_if_needed(output_path, session_id, guild_limit_bytes)

            # 6. Extract exact clan metadata via analyzer if Clan Battle (off event loop)
            analyzer_f_clan = None
            analyzer_e_clan = None
            analyzer_result = None
            if is_clan_battle:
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
                    logger.warning(f"[{session_id}] Failed to extract enemy clan via analyzer: {ae}")

            err_text = stderr.decode('utf-8', errors='ignore') if stderr else ""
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

            # 7. Upload
            embed.description = f"{info_line}\n\nStatus: Uploading..."
            await interaction.edit_original_response(embed=embed)
            
            file = discord.File(output_path, filename=f"tactical_{replay.filename.replace('.wowsreplay', '.mp4')}")
            embed.title = embed_title
            embed.color = embed_color
            embed.description = info_line
            await interaction.edit_original_response(embed=embed, attachments=[file])

            # 8. Smart Telemetry Dispatch (Non-blocking background harvest for Clan Battles)
            if ENABLE_SMART_PRODUCER and is_clan_battle and CB_TELEMETRY_WEBHOOK_URL:
                try:
                    replay_bytes = await asyncio.to_thread(replay_path.read_bytes)
                    telemetry_task = asyncio.create_task(
                        dispatch_smart_telemetry(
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
            err_text = stderr.decode('utf-8', errors='ignore')
            logger.error(f"STDERR:\n{err_text}")
            
            # Check for version mismatch markers in stderr
            if "REPLAY_VERSION_NEWER" in err_text:
                embed.title = "Unsupported Version"
                embed.color = 0xE67E22 # Orange
                # Extract the formatted message from the stderr report
                lines = [l.strip() for l in err_text.splitlines() if "REPLAY_VERSION_NEWER" in l]
                # Strip rootcause/anyhow error wrappers if present (e.g. "Error: REPLAY_VERSION_NEWER: ...")
                clean_msg = lines[0] if lines else ""
                if "REPLAY_VERSION_NEWER:" in clean_msg:
                    clean_msg = clean_msg.split("REPLAY_VERSION_NEWER:", 1)[1].strip()
                embed.description = clean_msg or "This replay is from a newer version of World of Warships than what the renderer currently supports. The renderer is being updated to support this new build; please check back in a few days!"
            elif "REPLAY_VERSION_OLDER" in err_text:
                embed.title = "Unsupported Version"
                embed.color = 0xE67E22 # Orange
                lines = [l.strip() for l in err_text.splitlines() if "REPLAY_VERSION_OLDER" in l]
                clean_msg = lines[0] if lines else ""
                if "REPLAY_VERSION_OLDER:" in clean_msg:
                    clean_msg = clean_msg.split("REPLAY_VERSION_OLDER:", 1)[1].strip()
                embed.description = clean_msg or "This replay is from an older version of World of Warships which is no longer supported by the renderer."
            elif "REPLAY_VERSION_UNSUPPORTED" in err_text:
                embed.title = "Unsupported Version"
                embed.color = 0xE67E22 # Orange
                lines = [l.strip() for l in err_text.splitlines() if "REPLAY_VERSION_UNSUPPORTED" in l]
                clean_msg = lines[0] if lines else ""
                if "REPLAY_VERSION_UNSUPPORTED:" in clean_msg:
                    clean_msg = clean_msg.split("REPLAY_VERSION_UNSUPPORTED:", 1)[1].strip()
                embed.description = clean_msg or "This replay version is not supported by the renderer."
            else:
                embed.title = "Render Failed"
                embed.color = 0xE74C3C # Red
                embed.description = "The render process encountered an error. Please verify the replay file."
                
            await interaction.edit_original_response(embed=embed)

    except Exception as e:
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
            # Release semaphore only if this invocation actually acquired it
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
